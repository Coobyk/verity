//! The quiet-bot loop. Each registered bot long-polls its own Bot API
//! updates; a work-lane DM from the owner gets: ⏳ while queued → 👀 →
//! typing → work → ✅ → rich replies (split at the 32k cap). Conversation
//! skips reactions entirely, even when model routing chooses the full chat
//! model instead of the cheap fast lane. No tool-call spam.
//! Bots live purely in 1:1 chats — only the owner's DM is answered;
//! everything else gets silence.
//!
//! Turns run concurrently — the poll loop spawns each message's work as
//! a task (bounded by [`max_turns`]), so a long-running turn doesn't
//! mute the bot. Every reply (and the ⏳ progress note) is sent as a
//! Telegram reply to the message that triggered it, so answers trace
//! back to their question no matter the completion order.
//!
//! If a user-side MTProto session is attached, each turn also carries the
//! recent DM transcript — bots can't read history themselves, so the
//! user's session reads it for them.
//!
//! Replies can carry `:::` markers the bridge strips and acts on:
//! - `:::remember k = v:::` — persist to the bot's memory table
//! - `:::tell name: msg:::` — run a turn for teammate `name`; it replies
//!   in the owner's DM as itself (bots can't see each other, so verity
//!   routes; a never-/started teammate can't DM and the handoff
//!   bounces back with a note)
//! - `:::spawn label: task:::` — fan out up to 3 short-lived helpers on
//!   the same harness; results fold into the reply as `<details>` blocks
//! - `:::backup:::` — 7z `~/verity` (minus `target/`) + `$HOME` settings
//!   into one archive, uploaded to the owner's DM
//! - `:::restart:::` — exit(0) once the turn's paperwork is done; the
//!   supervisor (`Restart=always`) comes back on the new binary
//! - `:::shutdown:::` — ask systemd to stop our own unit so it stays
//!   down; a bare exit would just be restarted, and the watchdog honors
//!   the asleep flag `stop_self` leaves behind

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use grammers_session::defs::PeerRef;
#[cfg(test)]
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::botapi::{BotApi, InputRichMessage};
use crate::harness::{Activity, Harness, TurnContext};
use crate::liveness::{self, Heartbeat};
use crate::mtproto::Tg;
use crate::rich::{split_markdown, RICH_LIMIT, TEXT_LIMIT};
use crate::store::{Bot, Store};
use crate::turn_coord::{BotTurnCoordinator, DelayPolicy, PendingMsg};
use crate::{Error, Result};

/// How many DM messages are fetched as turn context (when a user
/// session is attached).
const HISTORY_LIMIT: i32 = 30;
/// Per-message cap so one giant paste can't eat the whole transcript.
const HISTORY_MSG_CHARS: usize = 2_000;
/// Max teammates one reply may delegate to.
const MAX_TELLS: usize = 5;
/// How deep `tell` chains may go before being dropped (0 = human turn).
const MAX_TELL_DEPTH: u8 = 2;
/// Helpers folded into one reply (Akeru's "helpers, up to three").
const MAX_HELPERS: usize = 3;
/// A turn this slow gets a single edited progress message; deleted when
/// the real reply lands.
const PROGRESS_AFTER: Duration = Duration::from_secs(12);
const PROGRESS_TICK: Duration = Duration::from_secs(20);
/// Builds the harness for a bot's `provider` string (`pi`, `echo`,
/// `acp:<cmd> [args]`).
pub type MakeHarness = dyn Fn(&str) -> Arc<dyn Harness> + Send + Sync;

pub struct Bridge {
    /// sqlite connections aren't Send, so the bridge takes the db path and
    /// touches the store inside `spawn_blocking` only.
    pub db_path: PathBuf,
    pub make_harness: Arc<MakeHarness>,
    /// User-side session, for DM transcripts and chat ops. Absent in
    /// `--echo` or when the user isn't logged in.
    pub tg: Option<Arc<Tg>>,
    /// The owner's user id — bots answer DMs only from them. Without
    /// it no DM is trusted and every message is ignored.
    pub owner_id: Option<i64>,
}

/// Everything a turn needs besides the triggering message — cloneable so
/// detached `tell` turns can carry it.
#[derive(Clone)]
struct Env {
    db: PathBuf,
    make: Arc<MakeHarness>,
    tg: Option<Arc<Tg>>,
    /// The owner's user id — only they may DM the bots.
    owner_id: Option<i64>,
    /// Each bot's user-side peer — the dialog the owner's DM with that
    /// bot lives in. Resolved lazily on the first DM need (the dialog
    /// exists by definition then), cached per bot name.
    dm_peers: Arc<std::sync::Mutex<std::collections::HashMap<String, PeerRef>>>,
    /// Sign-of-life registry the watchdog timer reads.
    hb: Heartbeat,
    /// Owner typing/cloud-draft state observed through MTProto.
    typing: crate::mtproto::TypingTracker,
    /// Short-lived tokens for the browser MCP connect flow.
    connect_tokens: crate::mcp::ConnectTokens,
    /// Base URL used in connect links (public override, else local bind).
    api_base_url: Option<String>,
}

/// Supervisor sweep interval: how often the bridge looks for newly
/// registered bots and starts their loops.
const BOT_SWEEP: Duration = Duration::from_secs(10);
/// Longest a getUpdates 409-conflict backoff may grow — while a second
/// instance owns the token we keep one probe per this interval so we
/// resume on our own if the other poller ever goes away.
const CONFLICT_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// A poll loop's heartbeat may go quiet for at most this long before
/// the supervisor declares it wedged and kills it. Kept above
/// `CONFLICT_BACKOFF_MAX` + the 30s getUpdates long-poll so a standby
/// loop waiting out a token conflict isn't mistaken for dead.
const LOOP_STALL: u64 = 420;
/// Default `~/verity` → owner-DM backup cadence while `serve` runs;
/// `VERITY_BACKUP_EVERY` (seconds) overrides, `0` disables.
const DEFAULT_BACKUP_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

impl Bridge {
    /// Run every bot in the store forever. Individual bot loops log and
    /// keep polling on transient failures.
    pub async fn run(&self) -> Result<()> {
        let cfg = crate::config::Config::load().unwrap_or_default();
        let api_base_url = cfg
            .public_url
            .clone()
            .or_else(|| cfg.api_bind.as_ref().map(|b| format!("http://{b}")));
        let env = Env {
            db: self.db_path.clone(),
            make: self.make_harness.clone(),
            tg: self.tg.clone(),
            owner_id: self.owner_id,
            dm_peers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            hb: Heartbeat::default(),
            typing: crate::mtproto::TypingTracker::default(),
            connect_tokens: crate::mcp::ConnectTokens::default(),
            api_base_url,
        };
        let _ = crate::reminders::init(&env.db);
        env.hb.spawn_flusher();
        // MTProto typing/cloud-draft tracker. The user session sees the owner
        // typing in each bot DM; the per-bot coordinator uses this to stretch
        // interruption quiet windows from 5s to 10s.
        if let Some(tg) = env.tg.clone() {
            let typing = env.typing.clone();
            tokio::spawn(async move {
                loop {
                    match tg.updates().await {
                        Ok(events) => {
                            for event in events {
                                if let crate::mtproto::TgEvent::Typing { peer_id, active } = event {
                                    typing.record(peer_id, active);
                                }
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "typing tracker update drain failed");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            });
        }
        // Periodic backup of ~/verity into the owner's DM with the lead
        // bot — the off-machine copy that survives a dead laptop or a
        // move to a VM. First one lands a full interval in;
        // `/backup` or `:::backup:::` for now.
        let every = std::env::var("VERITY_BACKUP_EVERY")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_BACKUP_EVERY);
        if !every.is_zero() {
            let env = env.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    let bot = db_call(&env.db, |s| s.primary_bot()).await.ok().flatten();
                    match (bot, env.owner_id) {
                        (Some(b), Some(owner)) => {
                            let api = BotApi::new(&b.token);
                            match crate::backup::upload(&api, owner).await {
                                Ok(files) => {
                                    info!(n = files.len(), "backup uploaded to owner DM")
                                }
                                Err(e) => warn!(error = %e, "periodic backup failed"),
                            }
                        }
                        (None, _) => warn!("periodic backup skipped — no bots registered"),
                        (_, None) => warn!("periodic backup skipped — no owner id"),
                    }
                }
            });
        }
        // Webhook events and connect links share the HTTP API. It binds even
        // without a user session: Telegram-data routes may be unavailable, but
        // webhooks and the MCP connect UI must still work.
        let (webhook_tx, mut webhook_rx) = crate::webhooks::channel();
        if let Some(bind) = cfg.api_bind.clone() {
            let api = crate::api::Api {
                tg: env.tg.clone(),
                db: env.db.clone(),
                token: cfg.api_token.clone(),
                webhook_secret: cfg.webhook_secret.clone(),
                webhook_tx: Some(webhook_tx),
                connect_tokens: env.connect_tokens.clone(),
            };
            tokio::spawn(async move {
                if let Err(e) = crate::api::serve(&bind, api).await {
                    warn!(error = %e, "api server stopped");
                }
            });
        }

        // Webhook consumer: route each event to its requested bot (or the
        // primary bot) as a proactive owner-DM turn. The agent decides whether
        // it is worth telling the owner; `:::silent:::` suppresses the reply.
        {
            let env = env.clone();
            tokio::spawn(async move {
                while let Some(ev) = webhook_rx.recv().await {
                    let target = match ev.bot.as_deref() {
                        Some(name) => find_bot(&env.db, name).await,
                        None => None,
                    };
                    let target = match target {
                        Some(bot) => Some(bot),
                        None => db_call(&env.db, |s| s.primary_bot()).await.ok().flatten(),
                    };
                    let (Some(bot), Some(owner)) = (target, env.owner_id) else {
                        warn!(source = %ev.source, event = %ev.event, "webhook dropped — no target bot or owner");
                        continue;
                    };
                    let prompt = crate::webhooks::format_webhook_prompt(&ev);
                    let env2 = env.clone();
                    tokio::spawn(async move {
                        if let Err(e) = do_turn(
                            &env2,
                            &bot,
                            owner,
                            &prompt,
                            0,
                            None,
                            Activity::default(),
                            None,
                            None,
                        )
                        .await
                        {
                            warn!(bot = %bot.name, error = %e, "webhook turn failed");
                        }
                    });
                }
            });
        }

        // Reminder scheduler: sqlite is synchronous, so collection happens in
        // a blocking lane; each due reminder then becomes a proactive turn in
        // the DM it was created from.
        {
            let env = env.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                loop {
                    tick.tick().await;
                    let db = env.db.clone();
                    let due = match tokio::task::spawn_blocking(move || {
                        crate::reminders::take_due(&db, now_secs() as i64)
                    })
                    .await
                    {
                        Ok(Ok(due)) => due,
                        Ok(Err(e)) => {
                            warn!(error = %e, "reminder scan failed");
                            Vec::new()
                        }
                        Err(e) => {
                            warn!(error = %e, "reminder scan task failed");
                            Vec::new()
                        }
                    };
                    for reminder in due {
                        let Some(bot) = find_bot(&env.db, &reminder.bot).await else {
                            warn!(bot = %reminder.bot, id = reminder.id, "reminder dropped — bot missing");
                            continue;
                        };
                        let prompt = format!(
                            "[Reminder due (#{}): {}]
Text the owner naturally about this reminder (or run any requested task, delegating real work to the work-model subagents).",
                            reminder.id, reminder.text
                        );
                        let env2 = env.clone();
                        tokio::spawn(async move {
                            if let Err(e) = do_turn(
                                &env2,
                                &bot,
                                reminder.chat_id,
                                &prompt,
                                0,
                                None,
                                Activity::default(),
                                None,
                                None,
                            )
                            .await
                            {
                                warn!(bot = %bot.name, id = reminder.id, error = %e, "reminder turn failed");
                            }
                        });
                    }
                }
            });
        }
        // Supervisor: run a loop per bot in the store, and pick up bots
        // registered later (`bot new` or a `:::bot_new:::` marker) without
        // a restart.
        // A live loop: its task handle (abort on wedge, reap on death)
        // plus a heartbeat the poll loop stamps every iteration.
        struct LoopEntry {
            handle: tokio::task::JoinHandle<()>,
            beat: std::sync::Arc<std::sync::atomic::AtomicU64>,
        }
        let running = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            String,
            LoopEntry,
        >::new()));
        loop {
            env.hb.beat("_supervisor");
            let bots = db_call(&env.db, |s| s.list_bots())
                .await
                .unwrap_or_default();
            {
                // Reap the dead, then kill the wedged. A finished
                // handle means the loop exited (an unregistered record
                // stays gone — the sweep just won't respawn it). A
                // stale beat means the task is stuck inside a call —
                // abort it so the spawn below gives the bot a fresh
                // loop.
                let now = now_secs();
                let mut map = running.lock().unwrap();
                map.retain(|_, e| !e.handle.is_finished());
                map.retain(|name, e| {
                    let age = now.saturating_sub(e.beat.load(std::sync::atomic::Ordering::Relaxed));
                    if age > LOOP_STALL {
                        warn!(bot = %name, silent_secs = age, "loop wedged — killing for respawn");
                        e.handle.abort();
                        false
                    } else {
                        true
                    }
                });
            }
            if bots.is_empty() && running.lock().unwrap().is_empty() {
                warn!("no bots registered — `verity bot new`");
            }
            for bot in bots {
                if running.lock().unwrap().contains_key(&bot.name) {
                    continue;
                }
                let beat = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now_secs()));
                let (env, running2, beat2) = (env.clone(), running.clone(), beat.clone());
                let bot_name = bot.name.clone();
                let handle = tokio::spawn(async move {
                    loop {
                        match run_bot(&bot, &env, &beat2).await {
                            Ok(()) => break, // clean exit (only if polling ends gracefully)
                            Err(e) => {
                                warn!(bot = %bot.name, error = %e, "bot loop failed, restarting in 10s");
                                tokio::time::sleep(Duration::from_secs(10)).await;
                            }
                        }
                    }
                    // Free the slot — if the record still exists the
                    // sweep respawns us; a reset bot stays gone.
                    running2.lock().unwrap().remove(&bot.name);
                });
                running
                    .lock()
                    .unwrap()
                    .insert(bot_name.clone(), LoopEntry { handle, beat });
                info!(bot = %bot_name, "loop started");
            }
            tokio::time::sleep(BOT_SWEEP).await;
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn run_bot(bot: &Bot, env: &Env, beat: &std::sync::atomic::AtomicU64) -> Result<()> {
    let api = BotApi::new(&bot.token);
    let me = api.get_me().await?;
    // Bots are conversational only: Telegram's `/` menu stays empty even
    // though a few hidden developer commands are still parsed below.
    let _ = api.delete_my_commands().await;
    info!(bot = %bot.name, username = ?me.username, "polling");

    // Skip the offline backlog: confirm everything pending so a restart
    // doesn't re-answer stale messages. `offset = -1` returns only the
    // most recent update; acking it clears the queue.
    let mut offset = api
        .get_updates(-1, 0)
        .await
        .ok()
        .and_then(|u| u.last().map(|u| u.update_id + 1))
        .unwrap_or(0);

    // Media download / voice transcription run in small preprocessing tasks;
    // the conversational lane itself is single-threaded so rapid-fire texts
    // can interrupt and coalesce into one natural answer.
    let mut inflight = tokio::task::JoinSet::new();
    let coord = BotTurnCoordinator::new(DelayPolicy::default());
    // Consecutive getUpdates 409s — reset on the first clean poll.
    let mut conflicts = 0u32;

    // Crash recovery: leftover pending records mean the last run died
    // mid-turn. Re-queue them through the same coordinator; if several
    // belonged to one burst they naturally recombine.
    let owner = env.owner_id;
    for (mid, chat, text) in recover_pending(&env.db, &bot.name).await {
        warn!(bot = %bot.name, msg = mid, "resuming crashed turn");
        let Some(chat_id) = chat.or(owner) else {
            continue;
        };
        coord.push(PendingMsg {
            message_id: mid,
            chat_id,
            work_lane: uses_work_lane(&text),
            text,
        });
    }

    // The one conversational worker. It waits on the coordinator, runs the
    // harness turn, and requeues an interrupted batch without telling the
    // owner anything about the cancellation machinery.
    let worker = {
        let api = api.clone();
        let bot = bot.clone();
        let env = env.clone();
        let coord = coord.clone();
        let bot_peer_id = me.id;
        tokio::spawn(async move {
            loop {
                let typing = env.typing.clone();
                let (batch, cancel_rx) = coord
                    .next_batch(move || typing.is_typing(bot_peer_id, Duration::from_secs(12)))
                    .await;
                if batch.is_empty() {
                    continue;
                }
                let (message_id, chat_id, text) = crate::turn_coord::combine_messages(&batch);
                // Coalescing joins chat bubbles with newlines; that prompt
                // representation must not reclassify an all-chat burst as
                // work. The lane is the union of the per-message decisions.
                let work_lane = batch.iter().any(|m| m.work_lane);
                let result = handle_turn_inner(
                    &api,
                    &bot,
                    &env,
                    chat_id,
                    message_id,
                    &text,
                    work_lane,
                    Some(cancel_rx),
                    Some(coord.clone()),
                )
                .await;

                let cancelled = result.as_ref().err().is_some_and(is_turn_cancelled);
                if cancelled {
                    coord.requeue_interrupted(batch);
                    // No error bubble for an interruption — just remove the
                    // in-progress reaction and wait for the quiet window.
                    let _ = api.clear_reaction(chat_id, message_id).await;
                } else {
                    // The batch answers through its newest message only, so
                    // 👀/✅ land there. Clear the queued-work ⏳ from the
                    // rest — their turn never runs separately and the mark
                    // would linger forever. (Skipped on cancel: requeued
                    // messages are still waiting, so they keep the ⏳.)
                    for m in batch.iter().take(batch.len().saturating_sub(1)) {
                        if m.work_lane {
                            let _ = api.clear_reaction(m.chat_id, m.message_id).await;
                        }
                    }
                    // Every message in a coalesced batch had its own pending
                    // record. The representative turn clears only the newest;
                    // sweep the rest once the combined answer is finished.
                    let keys = batch
                        .iter()
                        .map(|m| {
                            (
                                pending_key(&bot.name, m.message_id, m.chat_id),
                                progress_key(&bot.name, m.message_id, m.chat_id),
                            )
                        })
                        .collect::<Vec<_>>();
                    let _ = db_call(&env.db, move |s| {
                        for (pkey, gkey) in keys {
                            s.kv_del(&pkey)?;
                            s.kv_del(&gkey)?;
                        }
                        Ok(())
                    })
                    .await;

                    if let Err(e) = result {
                        warn!(bot = %bot.name, error = %e, "turn failed");
                        if work_lane {
                            let _ = api.set_reaction(chat_id, message_id, "⚠️").await;
                        }
                        let detail: String = e.to_string().chars().take(300).collect();
                        report_turn_failure(&env, &bot, &api, chat_id, message_id, &detail).await;
                    }
                }
                coord.finish_turn();
            }
        })
    };

    loop {
        // Prove liveness to the supervisor's watchdog — a stale beat
        // (hung HTTP, deadlocked task) gets us aborted and respawned.
        beat.store(now_secs(), std::sync::atomic::Ordering::Relaxed);
        env.hb.beat(&bot.name);
        // Self-terminate if this bot was removed from the store (e.g.
        // by a confirmed reset) — otherwise the supervisor keeps us
        // alive.
        let n = bot.name.clone();
        match db_call(&env.db, move |s| s.get_bot(&n)).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                info!(bot = %bot.name, "unregistered — stopping loop");
                worker.abort();
                inflight.abort_all();
                return Ok(());
            }
            Err(e) => {
                // A transient store error (db lock, I/O) is NOT a
                // deletion — keep polling rather than dying silently.
                warn!(bot = %bot.name, error = %e, "store check failed — continuing");
            }
        }
        let updates = match api.get_updates(offset, 30).await {
            Ok(u) => {
                conflicts = 0;
                u
            }
            Err(e) => {
                // 409 = another getUpdates poller owns this token — a
                // second verity instance somewhere. Every retry can kill
                // the rightful poller's in-flight long-poll, so back off
                // instead of fighting at full rate: a duplicate instance
                // becomes a quiet standby that resumes if the other dies.
                if matches!(e, Error::BotApi { code: 409, .. }) {
                    conflicts += 1;
                    let wait =
                        Duration::from_secs(30 << conflicts.min(4)).min(CONFLICT_BACKOFF_MAX);
                    warn!(bot = %bot.name, backoff = ?wait, "getUpdates conflict — another poller owns this token");
                    // Chunked so a long standby backoff still proves the
                    // loop is alive to the watchdog.
                    let mut left = wait;
                    while !left.is_zero() {
                        let step = left.min(Duration::from_secs(60));
                        tokio::time::sleep(step).await;
                        env.hb.beat(&bot.name);
                        left -= step;
                    }
                } else {
                    warn!(bot = %bot.name, error = %e, "getUpdates failed, retrying");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                continue;
            }
        };
        for update in updates {
            offset = update.update_id + 1;
            // Confirm-button clicks for agent-requested destructive
            // ops — they land in the owner's DM where the quiz was
            // posted.
            if let Some(cb) = update.callback_query {
                if let (Some(data), Some(m)) = (cb.data, cb.message) {
                    let ours = m.chat.id > 0 && env.owner_id == Some(m.chat.id);
                    if ours {
                        let chat_id = m.chat.id;
                        match data.as_str() {
                            "v:cancel" => {
                                let _ = api.answer_callback_query(&cb.id, Some("cancelled")).await;
                                let _ = api.delete_message(chat_id, m.message_id).await;
                            }
                            d if d.starts_with("v:") => {
                                let mut f = d[2..].rsplitn(2, ':');
                                match (f.next(), f.next()) {
                                    (Some("ok"), Some(cmd)) => {
                                        let _ = api.answer_callback_query(&cb.id, None).await;
                                        run_command(&api, bot, env, chat_id, cmd, m.message_id)
                                            .await;
                                    }
                                    (Some("no"), Some(_)) => {
                                        let _ = api
                                            .answer_callback_query(&cb.id, Some("nope — try again"))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                continue;
            }
            if let Some(stopped) = update.stopped_message_generation {
                info!(bot = %bot.name, chat = stopped.chat.id, draft = ?stopped.draft_id, "owner stopped message generation");
                coord.cancel_active();
                continue;
            }
            let Some(msg) = update.message else { continue };
            // One home: the owner's DM with this bot (private chats
            // have positive ids). Strangers and groups get silence.
            if msg.chat.id <= 0
                || msg.from.as_ref().map(|u| u.id) != env.owner_id
                || env.owner_id.is_none()
            {
                continue;
            }
            if msg.from.as_ref().map(|u| u.is_bot).unwrap_or(true) {
                continue; // never react to bots (incl. ourselves)
            }
            // Preprocess in a side task (download media, transcribe voice,
            // format quotes, answer hidden dev commands), then push the ready
            // message into the single conversational coordinator.
            let (api, bot, env, coord) = (api.clone(), bot.clone(), env.clone(), coord.clone());
            inflight.spawn(async move {
                if let Some(pending) = preprocess_message(&api, &bot, &env, msg).await {
                    let queued_work = pending.work_lane;
                    let (mid, cid) = (pending.message_id, pending.chat_id);
                    let (_, queued) = coord.push_tracked(pending);
                    // Lane-blocked work wears ⏳ until its turn starts and
                    // `handle_turn_inner` swaps in 👀. The flag is sampled
                    // inside the coordinator's lock, so it can't race the
                    // lane opening; the reaction lands on this message
                    // only, away from the active turn's 👀/✅.
                    if queued && queued_work {
                        let _ = api.set_reaction(cid, mid, "⏳").await;
                    }
                }
            });
        }
        // Reap finished preprocessing tasks; log the ones that went down hard.
        while let Some(res) = inflight.try_join_next() {
            if let Err(e) = res {
                warn!(bot = %bot.name, error = %e, "message preprocessing task ended badly");
            }
        }
    }
}

/// Downloadable voice/audio media, normalized into the same attachment
/// shape used by `save_media`.
fn voice_attachment(msg: &crate::botapi::Message) -> Option<Attachment> {
    if let Some(v) = &msg.voice {
        if v.file_size.map(|s| s <= 20 * 1024 * 1024).unwrap_or(true) {
            return Some(Attachment {
                file_id: v.file_id.clone(),
                desc: "voice note".into(),
                ext: "ogg".into(),
            });
        }
    }
    if let Some(a) = &msg.audio {
        if a.file_size.map(|s| s <= 20 * 1024 * 1024).unwrap_or(true) {
            let ext = a
                .file_name
                .as_deref()
                .and_then(|n| n.rsplit_once('.'))
                .map(|(_, e)| e.chars().take(8).collect::<String>())
                .or_else(|| match a.mime_type.as_deref() {
                    Some("audio/mpeg") => Some("mp3".into()),
                    Some("audio/mp4") | Some("audio/x-m4a") => Some("m4a".into()),
                    Some("audio/ogg") | Some("audio/opus") => Some("ogg".into()),
                    Some("audio/wav") | Some("audio/x-wav") => Some("wav".into()),
                    _ => None,
                })
                .unwrap_or_else(|| "audio".into());
            return Some(Attachment {
                file_id: a.file_id.clone(),
                desc: "audio".into(),
                ext,
            });
        }
    }
    None
}

/// Message preprocessing: media/voice/quotes and hidden dev commands. The
/// returned pending message is ready for the bot's conversational lane.
async fn preprocess_message(
    api: &BotApi,
    bot: &Bot,
    env: &Env,
    msg: crate::botapi::Message,
) -> Option<PendingMsg> {
    // Text or caption; media gets downloaded and its local path appended so
    // the agent can inspect it. Voice/audio first become a transcript.
    let mut text = msg
        .text
        .clone()
        .or_else(|| msg.caption.clone())
        .unwrap_or_default();

    if let Some(att) = voice_attachment(&msg) {
        match save_media(api, &env.db, &bot.name, msg.message_id, &att).await {
            Ok(path) => {
                let cfg = crate::config::Config::load().unwrap_or_default();
                let mut voice_cfg = crate::voice::VoiceConfig::default();
                voice_cfg.custom_cmd = cfg.voice_cmd.clone();
                voice_cfg.model = cfg.voice_model.clone();
                let note = match crate::voice::transcribe(&path, &voice_cfg).await {
                    Ok(transcript) if !transcript.trim().is_empty() => {
                        format!("[Voice note]: {}", transcript.trim())
                    }
                    Ok(_) => "[Voice note transcription unavailable]".into(),
                    Err(e) => {
                        warn!(bot = %bot.name, error = %e, "voice transcription failed");
                        "[Voice note transcription unavailable]".into()
                    }
                };
                text = if text.is_empty() {
                    note
                } else {
                    format!("{text}\n\n{note}")
                };
            }
            Err(e) => warn!(bot = %bot.name, error = %e, "voice download failed"),
        }
    } else if let Some(att) = attachment(&msg) {
        match save_media(api, &env.db, &bot.name, msg.message_id, &att).await {
            Ok(path) => {
                let note = format!(
                    "[{} attached: {} — read this file to view it]",
                    att.desc,
                    path.display()
                );
                text = if text.is_empty() {
                    note
                } else {
                    format!("{text}\n\n{note}")
                };
            }
            Err(e) => {
                warn!(bot = %bot.name, error = %e, "attachment download failed")
            }
        }
    }

    // Classify the owner's fresh input before reply-quote context is
    // prepended. Quoted text is context for the agent, not a new work
    // request; otherwise replying "what gremlin" to a technical message
    // would inherit that message's paths and work vocabulary.
    let work_lane = uses_work_lane(&text);
    if let Some(quoted) = crate::reply::format_quoted_context(&msg) {
        text = if text.is_empty() {
            quoted
        } else {
            format!("{quoted}\n\n{text}")
        };
    }
    if text.trim().is_empty() {
        return None;
    }

    // Hidden developer commands. They are deliberately absent from
    // Telegram's command menu and never reach the agent.
    let t = text.trim();
    if t == "/settings" || t == "/set" || t.starts_with("/set ") {
        handle_settings(api, msg.chat.id, msg.message_id, t).await;
        return None;
    }
    if matches!(t, "/reset" | "/clear" | "/clearchat") {
        ask_quiz(api, msg.chat.id, &t[1..]).await;
        return None;
    }
    if t == "/backup" {
        let _ = api
            .send_message(msg.chat.id, "backing things up…", Some(msg.message_id))
            .await;
        let note = match crate::backup::upload(api, msg.chat.id).await {
            Ok(files) => format!("🗄 backed up {}", files.join(", ")),
            Err(e) => format!("⚠️ backup failed: {e}"),
        };
        let _ = api.send_message(msg.chat.id, &note, Some(msg.message_id)).await;
        return None;
    }
    // /start → the greeting ritual (sent once; the kv flag marks it).
    if t == "/start" {
        let gkey = format!("greeted:{}", bot.name);
        if let Some(g) = &bot.greeting {
            let _ = send_reply(api, msg.chat.id, g, Some(msg.message_id)).await;
            let _ = db_call(&env.db, move |s| s.kv_set(&gkey, "1")).await;
            return None;
        }
    }

    debug!(bot = %bot.name, %text, "turn request");
    let pkey = pending_key(&bot.name, msg.message_id, msg.chat.id);
    let pval = text.clone();
    if let Err(e) = db_call(&env.db, move |s| s.kv_set(&pkey, &pval)).await {
        warn!(bot = %bot.name, error = %e, "pending turn write failed");
    }
    Some(PendingMsg {
        message_id: msg.message_id,
        chat_id: msg.chat.id,
        text,
        work_lane,
    })
}

/// Compatibility pipeline used by the bridge unit tests: preprocess one
/// message and run it through the older semaphore lane. Production polling
/// uses `preprocess_message` + `BotTurnCoordinator` instead.
#[cfg(test)]
async fn handle_message(
    api: &BotApi,
    bot: &Bot,
    env: &Env,
    _chat_id: i64,
    sem: Arc<Semaphore>,
    msg: crate::botapi::Message,
) {
    let Some(pending) = preprocess_message(api, bot, env, msg).await else {
        return;
    };
    let _permit = match sem.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            if pending.work_lane {
                let _ = api
                    .set_reaction(pending.chat_id, pending.message_id, "⏳")
                    .await;
            }
            sem.acquire_owned().await.ok()
        }
    };
    if let Err(e) = handle_turn(
        api,
        bot,
        env,
        pending.chat_id,
        pending.message_id,
        &pending.text,
    )
    .await
    {
        warn!(bot = %bot.name, error = %e, "turn failed");
        if pending.work_lane {
            let _ = api
                .set_reaction(pending.chat_id, pending.message_id, "⚠️")
                .await;
        }
        let detail: String = e.to_string().chars().take(300).collect();
        report_turn_failure(
            &env,
            &bot,
            &api,
            pending.chat_id,
            pending.message_id,
            &detail,
        )
        .await;
    }
}

/// Send a turn-failure report through Healthity (the owner's health
/// reporter) when one is registered, keeping the main chat clean. Falls
/// back to the bot's own DM when Healthity is missing or can't reach the
/// owner yet.
async fn report_turn_failure(
    env: &Env,
    bot: &Bot,
    api: &BotApi,
    chat_id: i64,
    message_id: i64,
    detail: &str,
) {
    let text = format!(
        "# Health report — turn failed\n\n\
         - **Bot:** {}\n\
         - **What:** a reply turn errored out\n\
         - **Error:** {}\n\
         - **Status:** still up — only that turn failed",
        bot.name, detail
    );
    let healthity = db_call(&env.db, |s| {
        Ok(s.list_bots()?
            .into_iter()
            .find(|b| b.name.eq_ignore_ascii_case("healthity")))
    })
    .await
    .ok()
    .flatten();
    if let (Some(owner), Some(hb)) = (env.owner_id, healthity) {
        if !hb.name.eq_ignore_ascii_case(&bot.name) {
            let hb_api = BotApi::new(&hb.token);
            if hb_api
                .send_markdown_message(owner, &text, None)
                .await
                .is_ok()
                || hb_api.send_message(owner, &text, None).await.is_ok()
            {
                return;
            }
        }
    }
    if api
        .send_markdown_message(chat_id, &text, Some(message_id))
        .await
        .is_err()
    {
        let _ = api.send_message(chat_id, &text, Some(message_id)).await;
    }
}

/// Pending-turn records left by a dead run. One key per message —
/// `pending:<bot>:<mid>:<chat>`; older keys (`pending:<bot>:<mid>`,
/// pre-DM `pending:<bot>:<mid>:<chat>:<thread>`, and the legacy
/// single-slot `pending:<bot>` = `"<mid>\n<text>"`) still parse so a
/// mid-upgrade crash resumes. Returns `(message_id, chat, text)` —
/// `None` chat means "replay in the owner's DM".
async fn recover_pending(db: &Path, bot_name: &str) -> Vec<(i64, Option<i64>, String)> {
    let pfx = pending_prefix(bot_name);
    let gpfx = format!("progress:{bot_name}:");
    let legacy = format!("pending:{bot_name}");
    db_call(db, move |s| {
        let mut out = Vec::new();
        if let Some(v) = s.kv_get(&legacy)? {
            if let Some((mid, text)) = v.split_once('\n') {
                if let Ok(mid) = mid.parse::<i64>() {
                    out.push((mid, None, text.to_string()));
                }
            }
            let _ = s.kv_del(&legacy);
        }
        for (k, v) in s.kv_prefix(&pfx)? {
            let mut it = k[pfx.len()..].split(':');
            let Some(Ok(mid)) = it.next().map(|m| m.parse::<i64>()) else {
                continue;
            };
            let chat = it.next().and_then(|c| c.parse::<i64>().ok());
            // Ignore a leftover :<thread> segment — topics are gone;
            // only owner-DM records replay anyway.
            if chat.is_some_and(|c| c <= 0) {
                continue; // a pre-DM topic turn — nowhere to replay to
            }
            out.push((mid, chat, v));
        }
        // ⏳ ids whose turn already ended — nothing will reuse them.
        for (k, _) in s.kv_prefix(&gpfx)? {
            if s.kv_get(&k.replacen("progress:", "pending:", 1))?.is_none() {
                let _ = s.kv_del(&k);
            }
        }
        Ok(out)
    })
    .await
    .unwrap_or_default()
}

/// The user-side peer of this bot's DM with the owner — the dialog
/// where DM turns live. Resolved once per bot, then cached in `env`.
async fn dm_peer(env: &Env, api: &BotApi, bot: &Bot) -> Option<PeerRef> {
    if let Some(p) = env.dm_peers.lock().unwrap().get(&bot.name) {
        return Some(*p);
    }
    let tg = env.tg.as_ref()?;
    let me = api.get_me().await.ok()?;
    let p = tg.peer(&me.id.to_string()).await.ok()?;
    env.dm_peers.lock().unwrap().insert(bot.name.clone(), p);
    Some(p)
}

/// Post the arithmetic quiz that gates a destructive op. Triggered by
/// the agent's `:::clear|clearchat|reset:::` markers — Verity asks, a
/// human confirms; the op never runs on the agent's word alone.
/// `v:{cmd}:{verdict}` callbacks land in the DM the quiz was posted in.
async fn ask_quiz(api: &BotApi, chat_id: i64, cmd: &str) {
    let ask = match cmd {
        "clear" => "Wipe my memory? Can't undo this.",
        "clearchat" => "Delete every message in this chat AND wipe my memory? Can't undo.",
        "reset" => "Nuke EVERYTHING — every teammate bot but me, all memory? Can't undo.",
        _ => return,
    };
    // Quiz-confirm: pick the right answer among decoys.
    let mut rng = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(1);
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let (a, b) = (2 + next() % 8, 2 + next() % 8);
    let ans = a + b;
    let mut opts: Vec<u64> = vec![ans];
    while opts.len() < 4 {
        let d = (ans as i64 + (next() % 7) as i64 - 3).max(0) as u64;
        if !opts.contains(&d) {
            opts.push(d);
        }
    }
    for i in (1..opts.len()).rev() {
        opts.swap(i, (next() as usize) % (i + 1));
    }
    let row: Vec<(String, String)> = opts
        .iter()
        .map(|o| {
            let verdict = if *o == ans { "ok" } else { "no" };
            (o.to_string(), format!("v:{cmd}:{verdict}"))
        })
        .collect();
    let prompt = format!("{ask}\n\nTo confirm, tap the answer to {a} + {b}:");
    let _ = api
        .send_buttons(
            chat_id,
            &prompt,
            &[row, vec![("Cancel".into(), "v:cancel".into())]],
        )
        .await;
}

/// Execute a confirmed destructive op (button click landed in the DM
/// the quiz was posted in). `confirm_mid` is the prompt message to
/// clean up after.
async fn run_command(
    api: &BotApi,
    bot: &Bot,
    env: &Env,
    chat_id: i64,
    cmd: &str,
    confirm_mid: i64,
) {
    info!(bot = %bot.name, %cmd, "confirmed command executing");
    let n = bot.name.clone();
    let wipe = move |s: &Store| -> Result<()> {
        s.clear_memory(&n)?;
        s.kv_del(&format!("greeted:{n}"))?;
        s.kv_del(&format!("pending:{n}"))?;
        s.kv_del_prefix(&format!("pending:{n}:"))?;
        s.kv_del_prefix(&format!("progress:{n}:"))
    };
    match cmd {
        "clear" => {
            let _ = db_call(&env.db, wipe).await;
            crate::harness::reset_bot_sessions(&bot.name).await;
            let _ = api.delete_message(chat_id, confirm_mid).await;
            let _ = api.send_message(chat_id, "memory wiped", None).await;
        }
        "clearchat" => {
            // Delete every message (user-side with revoke — bots can't
            // list history), wipe memory, re-greet.
            if let (Some(tg), Some(peer)) = (&env.tg, dm_peer(env, api, bot).await) {
                let _ = tg.clear_chat(peer).await;
            }
            let _ = api.delete_message(chat_id, confirm_mid).await;
            let _ = db_call(&env.db, wipe).await;
            if let Some(g) = &bot.greeting {
                let _ = send_reply(api, chat_id, g, None).await;
            }
        }
        "reset" => {
            // 1. Forget every teammate — their DM with the owner stays,
            //    but their registration (and loop) dies here. The
            //    Telegram accounts themselves survive; `bot delete`
            //    kills one for good.
            let others = db_call(&env.db, |s| s.list_bots())
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|b| b.name != bot.name)
                .collect::<Vec<_>>();
            for b in others {
                let n = b.name.clone();
                let _ = db_call(&env.db, move |s| s.remove_bot(&n)).await;
            }
            // 2. Brain wipe: every memory row and transient flag, for
            //    every bot — not just ours.
            let _ = db_call(&env.db, |s| s.wipe_transient()).await;
            let _ = api.delete_message(chat_id, confirm_mid).await;
            // 3. Leave exactly one thing behind: a fresh backup in this
            //    DM, so the wipe still has a restore point.
            let note = match crate::backup::upload(api, chat_id).await {
                Ok(files) => format!("fresh backup above: {}", files.join(", ")),
                Err(e) => format!("backup failed: {e}"),
            };
            let _ = api
                .send_message(chat_id, &format!("🧹 clean slate — {note}"), None)
                .await;
            if let Some(g) = &bot.greeting {
                let _ = send_reply(api, chat_id, g, None).await;
            }
        }
        _ => {}
    }
}

/// A downloadable attachment found on a message.
struct Attachment {
    file_id: String,
    /// Human description for the prompt note — `image`, `file "x.pdf"`.
    desc: String,
    /// Extension for the local filename (no dot).
    ext: String,
}

/// Pick a message's attachment worth downloading: the largest photo
/// size, or a sent-as-file document. Stickers/video/voice don't make
/// the cut yet — they still show as `[media]` in the transcript.
fn attachment(msg: &crate::botapi::Message) -> Option<Attachment> {
    if let Some(photos) = &msg.photo {
        if let Some(p) = photos.iter().max_by_key(|p| p.width * p.height) {
            return Some(Attachment {
                file_id: p.file_id.clone(),
                desc: "image".into(),
                ext: "jpg".into(),
            });
        }
    }
    if let Some(d) = &msg.document {
        // Bot API getFile caps at 20 MB — don't bother past that.
        if d.file_size.map(|s| s > 20 * 1024 * 1024).unwrap_or(false) {
            return None;
        }
        let ext = d
            .file_name
            .as_deref()
            .and_then(|n| n.rsplit_once('.'))
            .map(|(_, e)| e.chars().take(8).collect::<String>())
            .unwrap_or_else(|| "bin".into());
        let desc = match &d.file_name {
            Some(n) => format!("file \"{n}\""),
            None => d
                .mime_type
                .as_deref()
                .and_then(|m| m.strip_prefix("image/").map(|_| "image".into()))
                .unwrap_or_else(|| "file".into()),
        };
        return Some(Attachment {
            file_id: d.file_id.clone(),
            desc,
            ext,
        });
    }
    None
}

/// Download an attachment to `<verity home>/media/<bot>/<msgid>.<ext>`
/// (the db dir is the bot home) and prune files older than a week.
async fn save_media(
    api: &BotApi,
    db: &Path,
    bot: &str,
    msg_id: i64,
    att: &Attachment,
) -> Result<PathBuf> {
    let dir = db
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("media")
        .join(bot);
    std::fs::create_dir_all(&dir)?;
    // Sweep stale downloads — media is only useful during its turn.
    let week = Duration::from_secs(7 * 24 * 3600);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t.elapsed().map(|a| a > week).unwrap_or(false))
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let remote = api.file_path(&att.file_id).await?;
    let dest = dir.join(format!("{msg_id}.{}", att.ext));
    api.download_file(&remote, &dest).await?;
    Ok(dest)
}

/// A turn may wait this long on the user-session transcript before
/// running context-free. Requests on a half-dead MTProto connection
/// stall until the kernel gives up (minutes) — parked turns then all
/// wake in one burst when the socket finally dies. `VERITY_HISTORY_TIMEOUT`
/// overrides (seconds).
fn history_timeout() -> Duration {
    std::env::var("VERITY_HISTORY_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(60))
}

/// Pull the recent owner↔bot transcript via the user session, as
/// `(sender, text)` pairs with oversized messages truncated.
async fn fetch_dm_history(tg: &Tg, peer: PeerRef) -> Vec<(String, String)> {
    let fetch = tg.dm_history(peer, HISTORY_LIMIT);
    match tokio::time::timeout(history_timeout(), fetch).await {
        Ok(Ok(msgs)) => history_pairs(msgs),
        Ok(Err(e)) => {
            debug!(error = %e, "dm history fetch failed; turn runs without it");
            Vec::new()
        }
        Err(_) => {
            warn!("dm history fetch timed out; turn runs without it");
            Vec::new()
        }
    }
}

/// Raw transcript messages → `(sender, text)` pairs, oversized texts
/// truncated.
fn history_pairs(msgs: Vec<crate::mtproto::TopicMessage>) -> Vec<(String, String)> {
    msgs.into_iter()
        .filter(|m| !m.text.is_empty())
        .map(|m| {
            let text = if m.text.chars().count() > HISTORY_MSG_CHARS {
                format!(
                    "{}…",
                    m.text.chars().take(HISTORY_MSG_CHARS).collect::<String>()
                )
            } else {
                m.text
            };
            (m.sender, text)
        })
        .collect()
}

/// Keep the "typing" indicator alive for the duration of a turn —
/// Telegram clears it after ~5s, so re-send every 4.
fn typing_keepalive(api: BotApi, chat_id: i64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(4)).await;
            if api.send_chat_action(chat_id, "typing").await.is_err() {
                return;
            }
        }
    })
}

/// After [`PROGRESS_AFTER`], post one progress message — a reply to the
/// triggering message so it's traceable — and edit it every
/// [`PROGRESS_TICK`] with the current activity label ("editing
/// bridge.rs") and the elapsed count. `existing` is the ⏳ a crashed
/// attempt at this same turn left behind: edit it in place rather than
/// stacking a fresh message per restart, and keep its id in `prog_key`
/// so the next resume finds it again. Returns the task handle and the
/// shared slot holding the message id (for later deletion).
fn progress_task(
    api: BotApi,
    db: PathBuf,
    chat_id: i64,
    reply_to: Option<i64>,
    activity: Activity,
    prog_key: String,
    existing: Option<i64>,
) -> (tokio::task::JoinHandle<()>, Arc<Mutex<Option<i64>>>) {
    let msg_id = Arc::new(Mutex::new(None));
    let slot = msg_id.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(PROGRESS_AFTER).await;
        let what = || {
            let a = activity.get();
            if a.is_empty() {
                "working".to_string()
            } else {
                a
            }
        };
        // Reuse the orphan a dead run left if it still exists; only a
        // missing/deleted one earns a fresh send.
        let id = match existing {
            Some(id)
                if api
                    .edit_message(chat_id, id, &format!("⏳ {}…", what()))
                    .await
                    .is_ok() =>
            {
                id
            }
            _ => {
                let Ok(m) = api
                    .send_message_silent(chat_id, &format!("⏳ {}…", what()), reply_to)
                    .await
                else {
                    return;
                };
                let key = prog_key.clone();
                let _ = db_call(&db, move |s| s.kv_set(&key, &m.message_id.to_string())).await;
                m.message_id
            }
        };
        *slot.lock().unwrap() = Some(id);
        let start = Instant::now();
        loop {
            tokio::time::sleep(PROGRESS_TICK).await;
            let text = format!("⏳ {}… {}s elapsed", what(), start.elapsed().as_secs());
            if api.edit_message(chat_id, id, &text).await.is_err() {
                return;
            }
        }
    });
    (handle, msg_id)
}

/// Everything `:::`-marked in a reply, by verb.
#[derive(Default)]
struct Markers {
    remember: Vec<(String, String)>,
    tell: Vec<(String, String)>,
    spawn: Vec<(String, String)>,
    /// (name, token, instructions, optional provider) from `bot_new`.
    bot_new: Vec<(String, String, String, Option<String>)>,
    /// `:::backup:::` — ship ~/verity to the owner's DM after the reply.
    backup: bool,
    /// `:::clear|clearchat|reset:::` — destructive ops the reply asks
    /// for. Each posts the arithmetic quiz; only a human's right answer
    /// actually runs it.
    cmds: Vec<String>,
    /// `:::pfp [seed]:::` — regenerate the bot's avatar.
    pfp: Option<u64>,
    /// `:::shutdown:::` / `:::restart:::` — how the service should die
    /// once this turn's paperwork is done.
    exit: Option<Exit>,
    /// `:::silent:::` — suppress an otherwise empty proactive reply.
    silent: bool,
    /// `:::remind <when> | <message>:::` entries.
    remind: Vec<(String, String)>,
    /// `:::remind_cancel <id>:::` entries.
    remind_cancel: Vec<i64>,
    /// `:::mcp_link [preset]:::` entries.
    mcp_link: Vec<Option<String>>,
}

/// How a turn asked for the service to end.
#[derive(Clone, Copy)]
enum Exit {
    /// `exit(0)` — `Restart=always` (or any supervisor) reloads us.
    Restart,
    /// `systemctl stop` our own unit — explicit stops don't restart.
    Stop,
}

/// What `do_turn` hands back: whether helpers ran (a ✅ is earned) plus
/// any request to end the service, enacted by the caller after the
/// pending record is cleared.
struct TurnOutcome {
    helpers: bool,
    exit: Option<Exit>,
}

/// CommonMark fenced code blocks (§4.5): up to three spaces of indent,
/// at least three backticks or tildes, and a matching, no-shorter closer.
struct Fence {
    ch: u8,
    len: usize,
}

impl Fence {
    fn open(line: &str) -> Option<Self> {
        let content = line.trim_start_matches(' ');
        if line.len() - content.len() > 3 {
            return None;
        }
        let ch = *content.as_bytes().first()?;
        if !matches!(ch, b'`' | b'~') {
            return None;
        }
        let len = content.bytes().take_while(|&b| b == ch).count();
        if len < 3 || (ch == b'`' && content[len..].contains('`')) {
            return None;
        }
        Some(Self { ch, len })
    }

    fn closes(&self, line: &str) -> bool {
        let content = line.trim_start_matches(' ');
        let len = content.bytes().take_while(|&b| b == self.ch).count();
        line.len() - content.len() <= 3 && len >= self.len && content[len..].trim().is_empty()
    }
}

/// Pull `:::verb …:::` lines out of a reply. Returns the cleaned reply
/// plus the parsed markers. Malformed markers never reach Telegram.
fn extract_markers(reply: &str) -> (String, Markers) {
    let mut kept = Vec::new();
    let mut markers = Markers::default();
    let mut fence: Option<Fence> = None;
    for line in reply.lines() {
        if let Some(f) = &fence {
            if f.closes(line) {
                fence = None;
            }
            kept.push(line);
            continue;
        }
        if let Some(f) = Fence::open(line) {
            fence = Some(f);
            kept.push(line);
            continue;
        }
        let t = line.trim();
        if t.starts_with(":::") && t.ends_with(":::") && t.len() > 6 {
            let inner = t[3..t.len() - 3].trim();
            // `:::split:::` is reply shaping, not bridge control — preserve it
            // verbatim so `reply::split_bubbles` can turn it into separate
            // Telegram bubbles after all other markers are stripped.
            if inner.eq_ignore_ascii_case("split") {
                kept.push(line);
                continue;
            }
            let (verb, rest) = inner
                .split_once(|c: char| c.is_whitespace() || c == ':')
                .map(|(v, r)| (v, r.trim_start_matches(':').trim()))
                .unwrap_or((inner, ""));
            let parsed = match verb {
                "remember" => rest.split_once('=').map(|(k, v)| (k.trim(), v.trim())),
                "tell" | "spawn" => rest.split_once(':').map(|(k, v)| (k.trim(), v.trim())),
                _ => None,
            };
            match verb {
                "remember" => {
                    if let Some((k, v)) = parsed.filter(|(k, v)| !k.is_empty() && !v.is_empty()) {
                        markers.remember.push((k.into(), v.into()));
                    }
                }
                "tell" => {
                    if let Some((n, m)) = parsed.filter(|(n, m)| !n.is_empty() && !m.is_empty()) {
                        markers.tell.push((n.into(), m.into()));
                    }
                }
                "spawn" => {
                    if let Some((l, t)) = parsed.filter(|(l, t)| !l.is_empty() && !t.is_empty()) {
                        markers.spawn.push((l.into(), t.into()));
                    }
                }
                "backup" => markers.backup = true,
                // Destructive ops route through the human's quiz, never
                // straight to execution.
                "clear" | "clearchat" | "reset" => markers.cmds.push(verb.into()),
                // `:::pfp:::` or `:::pfp <seed>:::` — new BallsMaker face.
                "pfp" => {
                    let seed = rest.parse::<u64>().ok().unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1)
                    });
                    markers.pfp = Some(seed);
                }
                "shutdown" => markers.exit = Some(Exit::Stop),
                "restart" => markers.exit = Some(Exit::Restart),
                "silent" => markers.silent = true,
                "remind" => {
                    if let Some((when, msg)) = rest.split_once('|') {
                        let (when, msg) = (when.trim(), msg.trim());
                        if !when.is_empty() && !msg.is_empty() {
                            markers.remind.push((when.into(), msg.into()));
                        }
                    }
                }
                "remind_cancel" => {
                    if let Ok(id) = rest.parse::<i64>() {
                        markers.remind_cancel.push(id);
                    }
                }
                "mcp_link" => markers.mcp_link.push((!rest.is_empty()).then(|| rest.to_string())),
                // `bot_new name | token | instructions [| provider]`
                "bot_new" => {
                    let mut f = rest.split('|').map(str::trim);
                    match (f.next(), f.next(), f.next(), f.next()) {
                        (Some(n), Some(t), Some(i), p)
                            if !n.is_empty() && !t.is_empty() && !i.is_empty() =>
                        {
                            markers.bot_new.push((
                                n.into(),
                                t.into(),
                                i.into(),
                                p.filter(|s| !s.is_empty()).map(String::from),
                            ));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            continue;
        }
        kept.push(line);
    }
    (kept.join("\n").trim().to_string(), markers)
}

/// Send a reply as one or more rich messages, falling back to plain text
/// (again split at the cap) when rich parsing rejects the markdown.
/// `reply_to` threads every part back to the triggering message.
async fn send_reply(api: &BotApi, chat_id: i64, reply: &str, reply_to: Option<i64>) -> Result<()> {
    let bubbles = crate::reply::split_bubbles(reply);
    for (bubble_ix, bubble) in bubbles.iter().enumerate() {
        if bubble_ix > 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let thread_to = if bubble_ix == 0 { reply_to } else { None };
        for part in split_markdown(bubble, RICH_LIMIT) {
            match api
                .send_rich_message(chat_id, InputRichMessage::markdown(&part), thread_to)
                .await
            {
                Ok(_) => continue,
                Err(e) => {
                    warn!(error = %e, "rich send failed, falling back to text");
                    for chunk in split_markdown(&part, TEXT_LIMIT) {
                        // Legacy markdown render first; raw text last resort.
                        if let Err(e) = api.send_markdown_message(chat_id, &chunk, thread_to).await {
                            warn!(error = %e, "legacy markdown send failed, sending raw");
                            api.send_message(chat_id, &chunk, thread_to).await?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn db_call<T: Send + 'static>(
    db: &Path,
    f: impl FnOnce(&Store) -> Result<T> + Send + 'static,
) -> impl std::future::Future<Output = Result<T>> + Send {
    let db = db.to_path_buf();
    async move {
        tokio::task::spawn_blocking(move || f(&Store::open(&db)?))
            .await
            .map_err(|e| Error::Other(e.to_string()))?
    }
}

/// `/settings` and `/set key value` — the chat-side settings menu. Any
/// owner DM can use it; secrets stay masked in the readout.
async fn handle_settings(api: &BotApi, chat_id: i64, mid: i64, text: &str) {
    let reply = if text == "/settings" {
        let cfg = crate::config::Config::load().unwrap_or_default();
        let mut out = String::from("settings — change with /set <key> <value>, clear with /set <key>\n\n");
        for line in cfg.render_settings() {
            out.push_str(&format!("{line}\n"));
        }
        out
    } else {
        let mut parts = text.splitn(3, ' ');
        let _cmd = parts.next();
        let key = parts.next().unwrap_or("");
        let value = parts.next().map(str::trim).filter(|v| !v.is_empty());
        match crate::config::Config::load() {
            Ok(mut cfg) => match cfg.set(key, value.map(String::from)) {
                Ok(()) => match cfg.save() {
                    Ok(()) => match value {
                        Some(v) => format!("{key} = {v}"),
                        None => format!("{key} cleared — back to default"),
                    },
                    Err(e) => format!("save failed: {e}"),
                },
                Err(e) => format!("{e}"),
            },
            Err(e) => format!("config: {e}"),
        }
    };
    let _ = send_reply(api, chat_id, &reply, Some(mid)).await;
}

/// A human-facing turn: work-lane reaction, typing keep-alive, progress
/// message on slow work, ✅ when the reply lands.
#[cfg(test)]
async fn handle_turn(
    api: &BotApi,
    bot: &Bot,
    env: &Env,
    chat_id: i64,
    message_id: i64,
    text: &str,
) -> Result<()> {
    handle_turn_inner(
        api,
        bot,
        env,
        chat_id,
        message_id,
        text,
        uses_work_lane(text),
        None,
        None,
    )
    .await
}

fn is_turn_cancelled(e: &Error) -> bool {
    matches!(e, Error::Harness(msg) if msg.contains("turn cancelled"))
}

#[allow(clippy::too_many_arguments)]
async fn handle_turn_inner(
    api: &BotApi,
    bot: &Bot,
    env: &Env,
    chat_id: i64,
    message_id: i64,
    text: &str,
    work_lane: bool,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    coord: Option<BotTurnCoordinator>,
) -> Result<()> {
    if work_lane {
        let _ = api.set_reaction(chat_id, message_id, "👀").await;
    }
    // Re-mark the turn pending under the current key: `handle_message`
    // already wrote it before queuing, but a recovered legacy record or a
    // failed early write would otherwise leave a mid-turn crash unrecoverable.
    let pkey = pending_key(&bot.name, message_id, chat_id);
    let pval = text.to_string();
    if let Err(e) = db_call(&env.db, move |s| s.kv_set(&pkey, &pval)).await {
        warn!(bot = %bot.name, error = %e, "pending turn write failed");
    }
    let _ = api.send_chat_action(chat_id, "typing").await;
    let keepalive = typing_keepalive(api.clone(), chat_id);
    let activity = Activity::default();
    // A crashed attempt at this turn may have left a ⏳ behind — hand
    // its id to the progress task so it edits in place instead of
    // stacking a fresh message on every restart.
    let gkey = progress_key(&bot.name, message_id, chat_id);
    let gkey2 = gkey.clone();
    let existing = db_call(&env.db, move |s| s.kv_get(&gkey2))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok());
    let (progress, progress_msg) = progress_task(
        api.clone(),
        env.db.clone(),
        chat_id,
        Some(message_id),
        activity.clone(),
        gkey.clone(),
        existing,
    );

    let result = do_turn(
        env,
        bot,
        chat_id,
        text,
        0,
        Some(message_id),
        activity,
        cancel,
        coord,
    )
    .await;

    keepalive.abort();
    progress.abort();
    let progress_id = *progress_msg.lock().unwrap();
    if let Some(id) = progress_id {
        let _ = api.delete_message(chat_id, id).await;
    }
    // Turn over — clear the pending record and the ⏳ id that rode
    // beside it, then resolve the 👀: ✅ only when the turn spawned
    // helpers; a plain reply leaves no mark. Chat-lane turns never wore one.
    let cancelled = result.as_ref().err().is_some_and(is_turn_cancelled);
    let pkey = pending_key(&bot.name, message_id, chat_id);
    if cancelled {
        // Interrupted turns are requeued by the coordinator, so their sqlite
        // pending record must survive. Only the transient progress id goes.
        let _ = db_call(&env.db, move |s| s.kv_del(&gkey)).await;
    } else {
        let _ = db_call(&env.db, move |s| {
            s.kv_del(&pkey)?;
            s.kv_del(&gkey)
        })
        .await;
    }
    if work_lane {
        match &result {
            Ok(o) if o.helpers => {
                let _ = api.set_reaction(chat_id, message_id, "✅").await;
            }
            Ok(_) => {
                let _ = api.clear_reaction(chat_id, message_id).await;
            }
            Err(_) => {} // upstream marks ⚠️, which also replaces the 👀
        }
    }
    // `:::shutdown:::` / `:::restart:::` fire only here: the reply is on
    // the wire and the pending record cleared, so a restart can never
    // resume into the same order to die. `tell`-routed turns don't reach
    // this — a handoff can't take the bridge down mid-flight.
    if let Ok(o) = &result {
        match o.exit {
            Some(Exit::Stop) => stop_self().await,
            Some(Exit::Restart) => {
                info!(bot = %bot.name, ":::restart::: — exiting for the supervisor");
                std::process::exit(0);
            }
            None => {}
        }
    }
    result.map(|_| ())
}

/// Per-message pending record — concurrent turns each get their own.
/// The chat id rides in the key so recovery replays into the DM the
/// trigger came from.
fn pending_key(bot_name: &str, message_id: i64, chat_id: i64) -> String {
    format!("pending:{bot_name}:{message_id}:{chat_id}")
}

/// A turn's ⏳ id, keyed by the same coordinates as its pending record.
/// Written when the progress message is sent so a crashed-and-resumed
/// turn edits it instead of posting another.
fn progress_key(bot_name: &str, message_id: i64, chat_id: i64) -> String {
    format!("progress:{bot_name}:{message_id}:{chat_id}")
}

fn pending_prefix(bot_name: &str) -> String {
    format!("pending:{bot_name}:")
}

/// Model for this turn: trivial prompts take the fast lane —
/// `VERITY_FAST_MODEL` replaces whatever the bot/provider is
/// configured with for this turn only. Real work keeps the configured
/// model (None → the provider spec's own default).
fn turn_model(configured: &Option<String>, text: &str) -> Option<String> {
    if let Some(model) = fast_lane_model(text) {
        Some(model)
    } else if quick_prompt(text) {
        configured.clone()
    } else {
        configured
            .clone()
            .or_else(|| crate::config::Config::load().map(|c| c.work_model()).ok())
    }
}

fn fast_lane_model(text: &str) -> Option<String> {
    if quick_prompt(text) {
        fast_model()
    } else {
        None
    }
}

/// `VERITY_FAST_MODEL` names the fast-lane model and overrides everything;
/// `off`/`none`/empty disables the lane (every turn uses the configured
/// model). Otherwise the `chat_model` setting wins, defaulting to
/// `agentastic:code-free-low` — free and quick to first token.
fn fast_model() -> Option<String> {
    match std::env::var("VERITY_FAST_MODEL") {
        Ok(v) => {
            let v = v.trim();
            return (!v.is_empty() && !matches!(v, "off" | "none" | "None"))
                .then(|| v.to_string());
        }
        Err(_) => {}
    }
    crate::config::Config::load()
        .map(|c| c.chat_model())
        .ok()
        .or_else(|| Some(crate::config::DEFAULT_CHAT_MODEL.into()))
}

/// Split text into lowercase alphanumeric words for deterministic lane
/// classification. Punctuation never extends a word, so `reading` is not a
/// `read` hit merely by substring accident (the stem rules below decide
/// which inflections count).
fn word_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Verb-stem hit: `fix` also covers `fixed`/`fixing`, but two-letter words
/// such as `pr` stay exact so `probably` and `price` are not pull requests.
fn stem_hit(words: &[String], stem: &str) -> bool {
    words.iter().any(|w| {
        if stem.len() <= 2 {
            w == stem
        } else {
            w.starts_with(stem)
        }
    })
}

fn word_hit(words: &[String], word: &str) -> bool {
    words.iter().any(|w| w == word)
}

fn phrase_hit(words: &[String], phrase: &str) -> bool {
    let phrase_words: Vec<&str> = phrase.split_whitespace().collect();
    !phrase_words.is_empty()
        && words.windows(phrase_words.len()).any(|w| {
            w.iter()
                .map(String::as_str)
                .eq(phrase_words.iter().copied())
        })
}

/// Vocabulary that implies tools, files, git, delegation, external
/// research, or operational state changes. Conversational/meta-writing
/// verbs (`add`, `write`, `read`, `change`, …) are not enough on their own:
/// "add capitalization" and "write shorter replies" are chat feedback, not
/// work. They count only beside a concrete artifact/system object.
fn has_work_vocabulary(text: &str) -> bool {
    let words = word_tokens(text);
    const STRONG_STEMS: &[&str] = &[
        "build",
        "fix",
        "implement",
        "port",
        "refactor",
        "deploy",
        "debug",
        "commit",
        "push",
        "merge",
        "review",
        "compile",
        "install",
        "backup",
        "restart",
        "shutdown",
        "spawn",
        "tell",
        "send",
        "snap",
        "test",
        "git",
        "code",
        "creat",
        "delete",
        "search",
        "research",
        "find",
        "open",
        "run",
        "update",
        "upgrade",
        "edit",
        "download",
        "upload",
        "fetch",
        "clone",
        "pull",
    ];
    if STRONG_STEMS.iter().any(|k| stem_hit(&words, k))
        || word_hit(&words, "pr")
        || phrase_hit(&words, "do it")
    {
        return true;
    }

    const SOFT_STEMS: &[&str] = &[
        "add", "remove", "change", "write", "read", "check", "look", "show", "list", "make",
    ];
    if !SOFT_STEMS.iter().any(|k| stem_hit(&words, k)) {
        return false;
    }

    const OBJECT_WORDS: &[&str] = &[
        "file",
        "files",
        "code",
        "codebase",
        "bug",
        "bugs",
        "test",
        "tests",
        "repo",
        "repository",
        "project",
        "feature",
        "function",
        "class",
        "module",
        "script",
        "parser",
        "docs",
        "documentation",
        "log",
        "logs",
        "disk",
        "server",
        "system",
        "crate",
        "rust",
        "cargo",
        "branch",
        "diff",
        "compiler",
        "build",
        "error",
        "errors",
        "verity",
        "bridge",
        "commit",
        "pr",
        "git",
        "mcp",
        "notion",
        "photo",
        "image",
        "video",
        "document",
        "documents",
        "backup",
        "database",
        "sqlite",
        "rs",
        "toml",
        "json",
        "py",
        "js",
        "ts",
        "md",
        "yaml",
        "yml",
    ];
    OBJECT_WORDS.iter().any(|k| word_hit(&words, k))
}

/// Is this prompt clearly chitchat for model-routing purposes? Deliberately
/// conservative — only short, single-line text with no markers, code, URLs,
/// paths, or work vocabulary qualifies. A false negative just means the turn
/// runs the full model, same as always; a false positive hands real work to
/// the cheap model.
fn quick_prompt(text: &str) -> bool {
    let t = text.trim();
    // file paths, incl. the attachment note
    let has_path = t.contains('/');
    if t.is_empty()
        || t.chars().count() > 120
        || t.contains('\n')
        || t.starts_with('/')
        || t.contains(":::")
        || t.contains("```")
        || t.contains("http")
        || t.contains("www.")
        || has_path
    {
        return false;
    }
    !has_work_vocabulary(t)
}

/// Should the owner's message visibly occupy the work lane (⏳/👀/⚠️)?
/// This is deliberately independent from `quick_prompt`: length, newlines,
/// quoted context, and fast-model availability affect model routing, but they
/// are not work. Reactions mean tools/files/delegation/research are likely;
/// ordinary conversation — including feedback the main thread may persist
/// with a memory marker — stays reaction-free.
fn uses_work_lane(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_lowercase();
    t.starts_with('/')
        || t.contains(":::")
        || t.contains("```")
        || lower.contains("http")
        || lower.contains("www.")
        || t.contains('/')
        || has_work_vocabulary(t)
}

/// Compact a collected week/month transcript into a bounded deterministic
/// digest. The first lines preserve chronology; omitted middle material is
/// explicitly marked so the summary remains truthful.
fn concise_history_summary(days: &str) -> String {
    const MAX: usize = 3_000;
    let clean = days
        .lines()
        .filter(|line| !line.starts_with("<!-- verity-entry:"))
        .collect::<Vec<_>>()
        .join("
");
    if clean.len() <= MAX {
        return clean.trim().to_string();
    }
    let head_len = MAX / 2;
    let tail_len = MAX - head_len - 80;
    let head: String = clean.chars().take(head_len).collect();
    let tail: String = clean
        .chars()
        .skip(clean.chars().count().saturating_sub(tail_len))
        .collect();
    format!("{}\n\n… older messages omitted …\n\n{}", head.trim_end(), tail.trim_start())
}

/// One turn of agent work for `bot` in `chat_id` (the owner's DM):
/// context → harness → markers → memory, helpers, tells → rich reply.
/// Shared by human turns (depth 0, via `handle_turn`) and `tell`-routed
/// teammate turns. `reply_to` threads the reply back to the triggering
/// message (None for bot-to-bot turns — there's no human message to
/// attach to). Returns `true` when the turn fanned out spawn helpers —
/// real work worth a ✅; plain chats get no final reaction. The
/// [`TurnOutcome`] also carries any `:::shutdown:::`/`:::restart:::`
/// request — the depth-0 caller enacts it once the pending record is
/// cleared.
async fn do_turn(
    env: &Env,
    bot: &Bot,
    chat_id: i64,
    text: &str,
    depth: u8,
    reply_to: Option<i64>,
    activity: Activity,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    turn_coord: Option<BotTurnCoordinator>,
) -> Result<TurnOutcome> {
    let api = BotApi::new(&bot.token);
    let harness = (env.make)(&bot.provider);

    // 1. Context: memory, active reminders, transcript, teammate roster,
    // Markdown history, and the bot's private workspace.
    let cfg = crate::config::Config::load().unwrap_or_default();
    let bot_name = bot.name.clone();
    let mut memory = db_call(&env.db, move |s| s.recall(&bot_name))
        .await
        .unwrap_or_default();
    let active_reminders = {
        let db = env.db.clone();
        let bot_name = bot.name.clone();
        tokio::task::spawn_blocking(move || crate::reminders::list(&db, &bot_name))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
    };
    for reminder in &active_reminders {
        memory.push((
            format!("reminder #{}", reminder.id),
            crate::reminders::format_reminder(reminder),
        ));
    }
    let peers = db_call(&env.db, {
        let me = bot.name.clone();
        move |s| {
            Ok(s.list_bots()?
                .into_iter()
                .filter(|b| b.name != me)
                .map(|b| b.name)
                .collect::<Vec<String>>())
        }
    })
    .await
    .unwrap_or_default();
    // The transcript is the owner↔bot dialog, read user-side — bots
    // can't read history themselves.
    let history = match &env.tg {
        Some(tg) => match dm_peer(env, &api, bot).await {
            Some(peer) => fetch_dm_history(tg, peer).await,
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    let bot_dir = crate::config::Config::bot_dir(&bot.name)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| "/".into()));
    if let Err(e) = std::fs::create_dir_all(&bot_dir) {
        warn!(bot = %bot.name, error = %e, "bot workspace creation failed");
    }
    let history_dir = crate::config::Config::bot_history_dir(&bot.name)
        .unwrap_or_else(|_| bot_dir.join("history"));
    if let Err(e) = std::fs::create_dir_all(&history_dir) {
        warn!(bot = %bot.name, error = %e, "bot history directory creation failed");
    }
    let history_summary = {
        let summary = crate::history::read_latest(&history_dir, 3000);
        (!summary.trim().is_empty()).then_some(summary)
    };
    let gkey = format!("greeted:{}", bot.name);
    let first_contact =
        depth == 0 && matches!(db_call(&env.db, move |s| s.kv_get(&gkey)).await, Ok(None));

    // Native draft streaming is best-effort. Agent text deltas go through
    // `stream_tx`; the streamer is stopped immediately before final bubbles.
    let stream_mode = crate::reply::StreamMode::parse(cfg.stream_replies());
    let (stream_tx, streamer) = if stream_mode == crate::reply::StreamMode::Off {
        (None, None)
    } else {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Some(tx),
            Some(crate::reply::DraftStreamer::start(
                api.clone(),
                chat_id,
                stream_mode,
                rx,
            )),
        )
    };
    let ctx = TurnContext {
        bot_name: bot.name.clone(),
        instructions: bot.instructions.clone(),
        memory,
        history,
        peers,
        first_contact,
        cwd: bot_dir,
        model: turn_model(&bot.model, text),
        mcp_servers: crate::mcp::acp_servers_for_session(),
        stream_tx,
        cancel,
        history_summary,
        repo_dir: crate::config::Config::home().ok(),
        activity,
    };

    // 2. Work.
    let out = match harness.run_turn(&ctx, text).await {
        Ok(out) => out,
        Err(e) => {
            if let Some(streamer) = streamer {
                streamer.stop().await;
            }
            return Err(e);
        }
    };
    if first_contact {
        let gkey = format!("greeted:{}", bot.name);
        let _ = db_call(&env.db, move |s| s.kv_set(&gkey, "1")).await;
    }
    let (mut reply, markers) = extract_markers(&out.reply);

    // 3. Memory markers persist under the acting bot's name.
    if !markers.remember.is_empty() {
        let bot_name = bot.name.clone();
        let mem = markers.remember.clone();
        db_call(&env.db, move |s| {
            for (k, v) in &mem {
                s.remember(&bot_name, k, v)?;
            }
            Ok(())
        })
        .await?;
    }

    // Reminder markers execute immediately. Confirmation text is used only
    // when the agent otherwise produced no visible reply.
    let mut marker_notes = Vec::new();
    for (when, message) in &markers.remind {
        let db = env.db.clone();
        let bot_name = bot.name.clone();
        let when = when.clone();
        let message = message.clone();
        let added = tokio::task::spawn_blocking(move || {
            crate::reminders::add(&db, &bot_name, chat_id, &when, &message, now_secs() as i64)
        })
        .await;
        match added {
            Ok(Ok(reminder)) => marker_notes.push(format!(
                "reminder set — {}",
                crate::reminders::format_reminder(&reminder)
            )),
            Ok(Err(e)) => warn!(bot = %bot.name, error = %e, "reminder add failed"),
            Err(e) => warn!(bot = %bot.name, error = %e, "reminder add task failed"),
        }
    }
    for id in &markers.remind_cancel {
        let db = env.db.clone();
        let bot_name = bot.name.clone();
        let id = *id;
        let cancelled = tokio::task::spawn_blocking(move || {
            crate::reminders::cancel(&db, &bot_name, id)
        })
        .await;
        match cancelled {
            Ok(Ok(true)) => marker_notes.push(format!("reminder #{id} cancelled")),
            Ok(Ok(false)) => marker_notes.push(format!("couldn't find active reminder #{id}")),
            Ok(Err(e)) => warn!(bot = %bot.name, error = %e, "reminder cancel failed"),
            Err(e) => warn!(bot = %bot.name, error = %e, "reminder cancel task failed"),
        }
    }

    // 4. Helpers: same harness, subtask prompt, results folded back as
    //    collapsible blocks in completion order. Helper output is raw —
    //    no marker recursion. Real work always uses the configured work model
    //    (Agentastic Code Free High by default) even when the parent was
    //    fast-lane chat.
    let mut helpers = tokio::task::JoinSet::new();
    for (label, task) in markers.spawn.iter().take(MAX_HELPERS) {
        let hctx = TurnContext {
            bot_name: format!("{}·{}", bot.name, label),
            instructions: "You are a short-lived helper. Do the task, report findings tersely."
                .into(),
            memory: vec![],
            history: vec![],
            peers: vec![],
            first_contact: false,
            cwd: ctx.cwd.clone(),
            model: Some(cfg.work_model()),
            mcp_servers: ctx.mcp_servers.clone(),
            stream_tx: None,
            cancel: ctx.cancel.clone(),
            history_summary: ctx.history_summary.clone(),
            repo_dir: ctx.repo_dir.clone(),
            activity: ctx.activity.clone(),
        };
        let (harness, label, task) = (harness.clone(), label.clone(), task.clone());
        helpers.spawn(async move { (label, harness.run_turn(&hctx, &task).await) });
    }
    while let Some(res) = helpers.join_next().await {
        match res {
            Ok((label, Ok(o))) => reply.push_str(&format!(
                "\n\n<details><summary>helper · {label}</summary>\n\n{}\n\n</details>",
                o.reply.trim()
            )),
            Ok((label, Err(e))) => {
                warn!(bot = %bot.name, helper = %label, error = %e, "helper failed")
            }
            Err(e) => warn!(bot = %bot.name, error = %e, "helper task panicked"),
        }
    }

    // 5. Reply — as this bot, in the DM the request came from. `silent`
    // suppresses only an empty proactive reply; nonempty text is still sent.
    if reply.trim().is_empty() && !markers.silent {
        reply = if marker_notes.is_empty() {
            "Done.".to_string()
        } else {
            marker_notes.join("\n")
        };
    }
    if let Some(streamer) = streamer {
        streamer.stop().await;
    }
    let mut sent_reply = false;
    if !(markers.silent && reply.trim().is_empty()) {
        if let Some(coord) = &turn_coord {
            coord.mark_sending();
        }
        send_reply(&api, chat_id, &reply, reply_to).await?;
        sent_reply = !reply.trim().is_empty();
    }

    // Rolling Markdown history is a convenience memory, never a turn-fatal
    // operation. Compaction/summaries are deterministic and local.
    if sent_reply {
        let history_dir2 = history_dir.clone();
        let user_text = text.to_string();
        let bot_name = bot.name.clone();
        let reply_text = reply.clone();
        let written = tokio::task::spawn_blocking(move || -> crate::Result<()> {
            let rollover = crate::history::append_turn(
                &history_dir2,
                now_secs() as i64,
                "owner",
                &user_text,
                &bot_name,
                &reply_text,
            )?;
            if rollover.compact_latest {
                crate::history::deterministic_compact_latest(&history_dir2, 12)?;
            }
            for (year, week) in rollover.missing_weeks {
                let days = crate::history::collect_week_days(&history_dir2, year, week)?;
                if !days.trim().is_empty() {
                    crate::history::write_weekly_summary(
                        &history_dir2,
                        year,
                        week,
                        &concise_history_summary(&days),
                    )?;
                }
            }
            for (year, month) in rollover.missing_months {
                let days = crate::history::collect_month_days(&history_dir2, year, month)?;
                if !days.trim().is_empty() {
                    crate::history::write_monthly_summary(
                        &history_dir2,
                        year,
                        month,
                        &concise_history_summary(&days),
                    )?;
                }
            }
            Ok(())
        })
        .await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(bot = %bot.name, error = %e, "history append failed"),
            Err(e) => warn!(bot = %bot.name, error = %e, "history append task failed"),
        }
    }

    // MCP connect links are private and short-lived; without any bind/public
    // URL the bot explains which setting is missing instead of printing a
    // broken link.
    for preset in &markers.mcp_link {
        let note = match &env.api_base_url {
            Some(base) => env.connect_tokens.connect_url(base, preset.as_deref()),
            None => "connect links need `public_url` or `api_bind` set in settings".into(),
        };
        let _ = send_reply(&api, chat_id, &note, reply_to).await;
    }

    // `:::backup:::` — the reply asked for a config snapshot; upload
    // ~/verity into this same DM.
    if markers.backup {
        let note = match crate::backup::upload(&api, chat_id).await {
            Ok(files) => format!("🗄 backed up {}", files.join(", ")),
            Err(e) => format!("⚠️ backup failed: {e}"),
        };
        let _ = api.send_message(chat_id, &note, reply_to).await;
    }

    // `:::clear|clearchat|reset:::` — destructive ops the reply asked
    // for. They never execute on the agent's word: each posts the
    // arithmetic quiz and only a human's right answer runs it.
    for cmd in &markers.cmds {
        ask_quiz(&api, chat_id, cmd).await;
    }

    // `:::pfp:::` — fresh BallsMaker avatar, uploaded as this bot.
    if let Some(seed) = markers.pfp {
        let note = match crate::pfp::render(seed, 512) {
            Ok(png) => match api.set_profile_photo(png).await {
                Ok(()) => format!("🎨 new face — seed {seed}"),
                Err(e) => format!("⚠️ pfp upload failed: {e}"),
            },
            Err(e) => format!("⚠️ pfp render failed: {e}"),
        };
        let _ = api.send_message(chat_id, &note, reply_to).await;
    }

    // 6. Tells: route work to teammates. The teammate answers in the
    //    owner's DM with it — a bot can't DM a user who never /started
    //    it, so that handoff bounces back with a note instead.
    //    Detached so this turn's reply isn't gated on another bot's
    //    runtime; depth-capped to keep bot-to-bot loops finite.
    if depth < MAX_TELL_DEPTH && !markers.tell.is_empty() {
        for (name, msg) in markers.tell.into_iter().take(MAX_TELLS) {
            let (target, env2) = (find_bot(&env.db, &name).await, env.clone());
            match target {
                Some(target) if target.name != bot.name => {
                    let origin = bot.name.clone();
                    let tname = target.name.clone();
                    let tuser = target.username.clone();
                    // Probe the DM with a typing action: it only succeeds
                    // if the owner once /started the teammate.
                    let tapi = BotApi::new(&target.token);
                    let dm = match env2.owner_id {
                        Some(o) => tapi.send_chat_action(o, "typing").await.is_ok(),
                        None => false,
                    };
                    let note = match (dm, env2.owner_id) {
                        (true, Some(o)) => {
                            let prompt = format!("Message from teammate {origin}: {msg}");
                            tokio::spawn(async move {
                                if let Err(e) =
                                    turn(&env2, &target, o, &prompt, depth + 1, None).await
                                {
                                    warn!(bot = %target.name, error = %e, "tell turn failed");
                                }
                            });
                            format!("📨 handed off to *{tname}* — they'll DM you back")
                        }
                        _ => {
                            let handle = tuser
                                .map(|u| format!("@{u}"))
                                .unwrap_or_else(|| "their bot".into());
                            format!(
                                "⚠️ can't hand off to *{tname}* — /start {handle} first, \
                                 then they'll be able to DM you"
                            )
                        }
                    };
                    let _ = api.send_markdown_message(chat_id, &note, reply_to).await;
                }
                _ => warn!(bot = %bot.name, teammate = %name, "tell: unknown teammate"),
            }
        }
    }

    // 7. bot_new: register a new teammate. The supervisor sweep picks it
    //    up within ~10s — /start its DM and it's live.
    for (name, token, instructions, provider) in markers.bot_new {
        let result = async {
            let me = BotApi::new(&token).get_me().await?;
            let username = me.username.unwrap_or_else(|| "?".into());
            let bot2 = Bot {
                name: name.clone(),
                token,
                username: Some(username.clone()),
                instructions,
                provider: provider.unwrap_or_else(|| bot.provider.clone()),
                model: None,
                greeting: None,
            };
            db_call(&env.db, move |s| s.add_bot(&bot2)).await?;
            Ok::<_, Error>(username)
        }
        .await;
        let note = match result {
            Ok(u) => format!("🤖 *{name}* registered (@{u}) — /start its DM to chat"),
            Err(e) => format!("⚠️ couldn't register *{name}*: {e}"),
        };
        let _ = api.send_markdown_message(chat_id, &note, reply_to).await;
    }
    Ok(TurnOutcome {
        helpers: !markers.spawn.is_empty(),
        exit: markers.exit,
    })
}

/// `:::shutdown:::` — die and stay dead. A bare `exit(0)` won't do:
/// under `Restart=always` the supervisor resurrects the process seconds
/// later, so the bridge asks systemd to stop its own unit instead — the
/// unit name is the last component of our own cgroup, and the stop
/// request survives the SIGTERM it provokes. The asleep flag goes down
/// first: without it the watchdog timer would resurrect the stopped
/// unit within a minute. Without systemd, exiting is the stop anyway.
async fn stop_self() {
    let flag = liveness::asleep_path();
    if let Some(d) = flag.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&flag, b"shutdown");
    let unit = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|cg| cg.trim().rsplit('/').next().map(String::from))
        .filter(|u| u.ends_with(".service"));
    let stopped = match &unit {
        Some(u) => {
            info!(unit = %u, ":::shutdown::: — stopping own unit");
            tokio::process::Command::new("systemctl")
                .args(["--user", "stop", u])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false)
        }
        None => false,
    };
    if !stopped {
        warn!(":::shutdown::: — no systemd unit to stop; exiting");
    }
    std::process::exit(0);
}

/// `do_turn` recurses through `tell` → `tokio::spawn` → `do_turn`, and
/// rustc can't prove the opaque `impl Future` Send through that cycle.
/// Spelling the recursion as a boxed `Send` future breaks it.
fn turn<'a>(
    env: &'a Env,
    bot: &'a Bot,
    chat_id: i64,
    text: &'a str,
    depth: u8,
    reply_to: Option<i64>,
) -> Pin<Box<dyn Future<Output = Result<TurnOutcome>> + Send + 'a>> {
    // Tell-routed turns have no progress message watching them — a
    // throwaway slot keeps the signature uniform.
    Box::pin(do_turn(
        env,
        bot,
        chat_id,
        text,
        depth,
        reply_to,
        Activity::default(),
        None,
        None,
    ))
}

async fn find_bot(db: &Path, name: &str) -> Option<Bot> {
    let want = name.to_lowercase();
    db_call(db, move |s| {
        Ok(s.list_bots()?
            .into_iter()
            .find(|b| b.name.to_lowercase() == want))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_lane_takes_only_chitchat() {
        for t in [
            "hi",
            "hey 👋",
            "what's 2+2?",
            "lol",
            "good morning, how are you?",
            "thanks!",
            "what's the capital of France",
            "Yeah it's alright just add capitalization",
            "don't write so long replies please that's too much reading",
            "what gremlin",
            "remember that I like pizza",
        ] {
            assert!(quick_prompt(t), "{t} should take the fast lane");
        }
        for t in [
            "port chromium to rust",
            "fix the bug in bridge.rs",
            "can you check disk space",
            "send a photo",
            "tell Healthity to say hi",
            "hi\nwhat's up",
            "look at /data/home/verity/src",
            "https://example.com",
            "what about this: ```code```",
            &"x".repeat(200),
            "",
        ] {
            assert!(!quick_prompt(t), "{t} should keep the full model");
        }
    }

    #[test]
    fn work_lane_separates_real_work_from_conversation() {
        for t in [
            "Yeah it's alright just add capitalization",
            "don't write so long replies please that's too much reading",
            "what gremlin",
            "remember that I like pizza",
            "a longer conversational note\nsplit across two lines",
            "probably just a passing thought",
        ] {
            assert!(!uses_work_lane(t), "{t} should stay reaction-free");
        }
        for t in [
            "fix the bug in bridge.rs",
            "can you check disk space",
            "read this file",
            "write documentation for the parser",
            "add a retry feature",
            "look at bridge.rs",
            "show the diff",
            "search the web for rust async channels",
            "tell Healthity to say hi",
            "do it",
            "look at /data/home/verity/src",
            "https://example.com",
        ] {
            assert!(uses_work_lane(t), "{t} should keep the work reactions");
        }
    }

    #[test]
    fn coalesced_chat_burst_stays_off_the_work_lane() {
        let batch = [
            PendingMsg {
                message_id: 1,
                chat_id: 42,
                text: "what gremlin".into(),
                work_lane: uses_work_lane("what gremlin"),
            },
            PendingMsg {
                message_id: 2,
                chat_id: 42,
                text: "yeah exactly".into(),
                work_lane: uses_work_lane("yeah exactly"),
            },
        ];
        let (_, _, combined) = crate::turn_coord::combine_messages(&batch);
        assert!(combined.contains('\n'));
        assert!(
            !batch.iter().any(|m| m.work_lane),
            "newline joining must not turn a chat burst into work"
        );

        let mixed = PendingMsg {
            message_id: 3,
            chat_id: 42,
            text: "fix it".into(),
            work_lane: uses_work_lane("fix it"),
        };
        assert!(
            [batch[0].clone(), batch[1].clone(), mixed]
                .iter()
                .any(|m| m.work_lane),
            "one work message in a burst keeps the whole turn on the work lane"
        );
    }

    #[test]
    fn strips_remember_markers() {
        let reply = "Here you go.\n:::remember color = blue:::\nDone!";
        let (clean, m) = extract_markers(reply);
        assert_eq!(clean, "Here you go.\nDone!");
        assert_eq!(m.remember, vec![("color".to_string(), "blue".to_string())]);
    }

    #[test]
    fn parses_tell_and_spawn() {
        let reply = "On it.\n:::tell scout: price check LIS:::\n:::spawn draft: write a haiku:::";
        let (clean, m) = extract_markers(reply);
        assert_eq!(clean, "On it.");
        assert_eq!(
            m.tell,
            vec![("scout".to_string(), "price check LIS".to_string())]
        );
        assert_eq!(
            m.spawn,
            vec![("draft".to_string(), "write a haiku".to_string())]
        );
    }

    #[test]
    fn drops_malformed_markers_quietly() {
        let reply = "ok\n:::remember novalue:::\n:::tell nobody:::\n:::unknown x:::";
        let (clean, m) = extract_markers(reply);
        assert_eq!(clean, "ok");
        assert!(m.remember.is_empty() && m.tell.is_empty() && m.spawn.is_empty());
    }

    #[test]
    fn restart_markers_respect_code_fences() {
        for reply in [
            "```\n:::restart:::\n```",
            "~~~rust\n:::restart:::\n~~~",
            "````text\n```\n:::restart:::\n````",
            "~~~\n```\n:::restart:::\n~~~",
            "```\n```not a closer\n:::restart:::\n```",
            "```\n:::restart:::",
            "   ```rust\n:::restart:::\n   ```",
            "`:::restart:::`",
            "Example: `:::restart:::`",
            "",
        ] {
            let (clean, m) = extract_markers(reply);
            assert!(m.exit.is_none(), "unexpected restart for {reply:?}");
            assert_eq!(clean, reply.trim());
        }
    }

    #[test]
    fn restart_markers_outside_code_fences() {
        for reply in [
            ":::restart:::",
            "```rust\nexample\n```\n:::restart:::",
            "~~~\nexample\n~~~~\n:::restart:::",
            ":::restart:::\n```\n:::shutdown:::\n```",
            "text with ``` inline\n:::restart:::",
        ] {
            let (_, m) = extract_markers(reply);
            assert!(matches!(m.exit, Some(Exit::Restart)), "{reply:?}");
        }
    }

    #[test]
    fn parses_exit_markers() {
        let (clean, m) = extract_markers("bye\n:::shutdown:::");
        assert_eq!(clean, "bye");
        assert!(matches!(m.exit, Some(Exit::Stop)));
        let (_, m) = extract_markers("brb\n:::restart:::");
        assert!(matches!(m.exit, Some(Exit::Restart)));
    }

    #[test]
    fn parses_reminder_markers() {
        let reply = "sure
:::remind in 20m | stretch:::
:::remind tomorrow 09:00 | standup:::";
        let (clean, m) = extract_markers(reply);
        assert_eq!(clean, "sure");
        assert_eq!(
            m.remind,
            vec![
                ("in 20m".to_string(), "stretch".to_string()),
                ("tomorrow 09:00".to_string(), "standup".to_string())
            ]
        );
    }

    #[test]
    fn parses_reminder_cancel_marker() {
        let (clean, m) = extract_markers("gone
:::remind_cancel 42:::");
        assert_eq!(clean, "gone");
        assert_eq!(m.remind_cancel, vec![42]);
    }

    #[test]
    fn parses_mcp_link_with_and_without_preset() {
        let (clean, m) = extract_markers("connect
:::mcp_link:::
:::mcp_link notion:::");
        assert_eq!(clean, "connect");
        assert_eq!(m.mcp_link, vec![None, Some("notion".to_string())]);
    }

    #[test]
    fn parses_silent_marker() {
        let (clean, m) = extract_markers(":::silent:::");
        assert_eq!(clean, "");
        assert!(m.silent);
    }

    #[test]
    fn split_marker_survives_extraction_on_its_own_line() {
        let reply = "first
:::split:::
second";
        let (clean, m) = extract_markers(reply);
        assert_eq!(clean, reply);
        assert!(!m.silent);
        assert_eq!(crate::reply::split_bubbles(&clean), vec!["first", "second"]);
    }

    /// A bare-bones mock of the Bot API HTTP surface: records each method
    /// + body and answers with canned results — enough to drive a whole
    ///   turn without Telegram.
    struct MockApi {
        base: String,
        calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn mock_api() -> MockApi {
        use serde_json::json;
        let calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls2 = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let calls = calls2.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let header_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    let len = head
                        .to_lowercase()
                        .split("content-length:")
                        .nth(1)
                        .and_then(|s| s.split_whitespace().next())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < header_end + len {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body: serde_json::Value =
                        serde_json::from_slice(&buf[header_end..buf.len().min(header_end + len)])
                            .unwrap_or(json!({}));
                    let method = path.rsplit('/').next().unwrap_or("").to_string();
                    calls.lock().unwrap().push((method.clone(), body));
                    let result = match method.as_str() {
                        "getMe" => {
                            json!({"id":1,"is_bot":true,"first_name":"Mock","username":"mockbot"})
                        }
                        "getUpdates" => json!([]),
                        "sendMessage" | "sendRichMessage" => json!({
                            "message_id": 1,
                            "chat": {"id": 4242, "type": "private"},
                            "date": 0
                        }),
                        _ => json!(true),
                    };
                    let payload =
                        serde_json::to_string(&json!({"ok": true, "result": result})).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        MockApi {
            base: format!("http://127.0.0.1:{port}"),
            calls,
            _server: server,
        }
    }

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct EnvOverride {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvOverride {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvOverride {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_message_survives_restart() {
        let _env_guard = ENV_LOCK.lock().await;
        let _fast_model = EnvOverride::set("VERITY_FAST_MODEL", "test-fast-model");
        let mock = mock_api().await;
        let dir = std::env::temp_dir().join(format!("verity-queued-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let env = Env {
            db: dir.join("state.sqlite"),
            make: Arc::new(|_: &str| -> Arc<dyn Harness> { Arc::new(crate::harness::EchoHarness) }),
            tg: None,
            owner_id: Some(4242),
            dm_peers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            hb: Heartbeat::default(),
            typing: crate::mtproto::TypingTracker::default(),
            connect_tokens: crate::mcp::ConnectTokens::default(),
            api_base_url: None,
        };
        let bot = Bot {
            name: "scout".into(),
            token: "TESTTOKEN".into(),
            username: Some("scoutbot".into()),
            instructions: String::new(),
            provider: "echo".into(),
            model: None,
            greeting: None,
        };
        let api = BotApi::new("TESTTOKEN").with_base(&mock.base);
        let db = env.db.clone();
        let task = tokio::spawn(async move {
            let msg = serde_json::from_value(serde_json::json!({
                "message_id": 42, "chat": {"id": 4242, "type": "private"},
                "date": 0, "text": "queued hello"
            }))
            .unwrap();
            handle_message(&api, &bot, &env, 4242, Arc::new(Semaphore::new(0)), msg).await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !recover_pending(&db, "scout").await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !mock
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(m, _)| m == "setMessageReaction"),
            "fast-lane queueing should be reaction-free"
        );
        assert!(!task.is_finished());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let pending = recover_pending(&db, "scout").await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(pending, vec![(42, Some(4242), "queued hello".into())]);
    }

    /// Queued work is recorded in sqlite and wears ⏳ until a lane opens;
    /// `handle_turn` replaces it with 👀 when the turn actually starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_work_turn_wears_clock_until_started() {
        let _env_guard = ENV_LOCK.lock().await;
        let _fast_model = EnvOverride::set("VERITY_FAST_MODEL", "test-fast-model");
        let mock = mock_api().await;
        let dir = std::env::temp_dir().join(format!("verity-queued-work-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let env = Env {
            db: dir.join("state.sqlite"),
            make: Arc::new(|_: &str| -> Arc<dyn Harness> { Arc::new(crate::harness::EchoHarness) }),
            tg: None,
            owner_id: Some(4242),
            dm_peers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            hb: Heartbeat::default(),
            typing: crate::mtproto::TypingTracker::default(),
            connect_tokens: crate::mcp::ConnectTokens::default(),
            api_base_url: None,
        };
        let bot = Bot {
            name: "scout".into(),
            token: "TESTTOKEN".into(),
            username: Some("scoutbot".into()),
            instructions: String::new(),
            provider: "echo".into(),
            model: None,
            greeting: None,
        };
        let api = BotApi::new("TESTTOKEN").with_base(&mock.base);
        let db = env.db.clone();
        let task = tokio::spawn(async move {
            let msg = serde_json::from_value(serde_json::json!({
                "message_id": 42, "chat": {"id": 4242, "type": "private"},
                "date": 0, "text": "fix the queued-work reaction"
            }))
            .unwrap();
            handle_message(&api, &bot, &env, 4242, Arc::new(Semaphore::new(0)), msg).await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !recover_pending(&db, "scout").await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let clocked = mock.calls.lock().unwrap().iter().any(|(m, b)| {
                    m == "setMessageReaction" && b["reaction"][0]["emoji"].as_str() == Some("⏳")
                });
                if clocked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let reactions: Vec<String> = mock
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "setMessageReaction")
            .filter_map(|(_, b)| b["reaction"][0]["emoji"].as_str().map(str::to_string))
            .collect();
        assert_eq!(reactions, ["⏳"], "queued work should wear only ⏳");
        assert!(!task.is_finished());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let pending = recover_pending(&db, "scout").await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            pending,
            vec![(42, Some(4242), "fix the queued-work reaction".into())]
        );
    }

    /// Full work-lane turn against the mock: 👀 → typing → work → rich
    /// reply → ✅. Exercises `handle_turn` end to end, DB included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_flow_against_mock_api() {
        let _env_guard = ENV_LOCK.lock().await;
        let mock = mock_api().await;
        let _api_base = EnvOverride::set("VERITY_BOT_API_BASE", &mock.base);
        let _fast_model = EnvOverride::set("VERITY_FAST_MODEL", "test-fast-model");

        let dir = std::env::temp_dir().join(format!("verity-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let _verity_home = EnvOverride::set("VERITY_HOME", home.to_str().unwrap());
        let env = Env {
            db: dir.join("state.sqlite"),
            make: Arc::new(|_: &str| -> Arc<dyn Harness> { Arc::new(crate::harness::EchoHarness) }),
            tg: None,
            owner_id: Some(4242),
            dm_peers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            hb: Heartbeat::default(),
            typing: crate::mtproto::TypingTracker::default(),
            connect_tokens: crate::mcp::ConnectTokens::default(),
            api_base_url: None,
        };
        let bot = Bot {
            name: "scout".into(),
            token: "TESTTOKEN".into(),
            username: Some("scoutbot".into()),
            instructions: String::new(),
            provider: "echo".into(),
            model: None,
            greeting: None,
        };
        let api = BotApi::new("TESTTOKEN").with_base(&mock.base);

        // The owner's DM with the bot — chat id is their user id.
        handle_turn(&api, &bot, &env, 4242, 42, "fix hello verity")
            .await
            .unwrap();

        let calls = mock.calls.lock().unwrap();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert!(
            methods.contains(&"sendChatAction"),
            "typing action: {methods:?}"
        );
        assert!(
            methods.contains(&"sendRichMessage"),
            "rich reply: {methods:?}"
        );

        let rich = calls
            .iter()
            .find(|(m, _)| m == "sendRichMessage")
            .expect("rich reply");
        let md = rich.1["rich_message"]["markdown"].as_str().unwrap_or("");
        assert!(md.contains("heard: fix hello verity"), "reply body: {md}");
        // The answer threads back to the message that asked (id 42).
        assert_eq!(
            rich.1["reply_parameters"]["message_id"].as_i64(),
            Some(42),
            "reply_parameters: {}",
            rich.1
        );

        let reactions: Vec<&str> = calls
            .iter()
            .filter(|(m, _)| m == "setMessageReaction")
            .filter_map(|(_, b)| b["reaction"][0]["emoji"].as_str())
            .collect();
        assert_eq!(reactions, ["👀"], "👀 set, then cleared on plain reply");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fast-lane chat still gets a typed, threaded answer, but leaves the
    /// triggering message completely reaction-free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_lane_turn_is_reaction_free() {
        let _env_guard = ENV_LOCK.lock().await;
        let mock = mock_api().await;
        let _api_base = EnvOverride::set("VERITY_BOT_API_BASE", &mock.base);
        let _fast_model = EnvOverride::set("VERITY_FAST_MODEL", "test-fast-model");

        let dir = std::env::temp_dir().join(format!("verity-fast-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let _verity_home = EnvOverride::set("VERITY_HOME", home.to_str().unwrap());
        let env = Env {
            db: dir.join("state.sqlite"),
            make: Arc::new(|_: &str| -> Arc<dyn Harness> { Arc::new(crate::harness::EchoHarness) }),
            tg: None,
            owner_id: Some(4242),
            dm_peers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            hb: Heartbeat::default(),
            typing: crate::mtproto::TypingTracker::default(),
            connect_tokens: crate::mcp::ConnectTokens::default(),
            api_base_url: None,
        };
        let bot = Bot {
            name: "scout".into(),
            token: "TESTTOKEN".into(),
            username: Some("scoutbot".into()),
            instructions: String::new(),
            provider: "echo".into(),
            model: None,
            greeting: None,
        };
        let api = BotApi::new("TESTTOKEN").with_base(&mock.base);

        for (mid, text) in [
            (42, "hello verity"),
            (43, "Yeah it's alright just add capitalization"),
            (
                44,
                "don't write so long replies please that's too much reading",
            ),
            (45, "what gremlin"),
        ] {
            handle_turn(&api, &bot, &env, 4242, mid, text)
                .await
                .unwrap();
        }

        let calls = mock.calls.lock().unwrap();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert!(
            methods.contains(&"sendChatAction"),
            "typing action: {methods:?}"
        );
        assert!(
            methods.contains(&"sendRichMessage"),
            "rich reply: {methods:?}"
        );
        assert!(
            !methods.contains(&"setMessageReaction"),
            "fast-lane reactions: {methods:?}"
        );

        let rich = calls
            .iter()
            .filter(|(m, _)| m == "sendRichMessage")
            .next_back()
            .expect("rich reply");
        let md = rich.1["rich_message"]["markdown"].as_str().unwrap_or("");
        assert!(md.contains("heard: what gremlin"), "reply body: {md}");
        assert_eq!(
            rich.1["reply_parameters"]["message_id"].as_i64(),
            Some(45),
            "reply_parameters: {}",
            rich.1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

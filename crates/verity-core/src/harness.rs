//! Provider seam. Every bot runs behind a `Harness`; the bridge doesn't
//! care whether the agent is an embedded pi-agent or an external ACP CLI.
//!
//! Providers (the `provider` column on a bot record):
//! - `pi` — drives the `pi`/`pirs` binary in print mode (one subprocess
//!   per turn; works today, uses pi's own auth.json)
//! - `echo` — plumbing test, no agent
//! - `acp:<cmd> [args]` — any agent CLI speaking the Agent Client
//!   Protocol over stdio (claude-code-acp, codex acp, `pi --acp`, …)

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::{Error, Result};

/// One completed turn of agent work.
#[derive(Debug)]
pub struct TurnOutput {
    /// Final reply, as Telegram Rich Markdown.
    pub reply: String,
}

/// Shared one-line "what the agent is doing right now". Harnesses that
/// stream events (ACP) write it on every tool call / text chunk; the
/// bridge's ⏳ progress message reads it each tick. Providers with no
/// event stream just leave it empty → "working".
#[derive(Debug, Clone, Default)]
pub struct Activity(Arc<Mutex<String>>);

impl Activity {
    pub fn set(&self, label: impl Into<String>) {
        *self.0.lock().unwrap() = label.into();
    }
    pub fn get(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

/// Context handed to the harness for one turn.
#[derive(Debug, Clone)]
pub struct TurnContext {
    pub bot_name: String,
    pub instructions: String,
    pub memory: Vec<(String, String)>,
    /// Recent DM messages as `(sender, text)`, oldest-first. The human's
    /// current request is included as the last entry — the agent replies to it.
    pub history: Vec<(String, String)>,
    /// Names of the other registered bots (this bot excluded) —
    /// teammates reachable via `:::tell name: …:::`.
    pub peers: Vec<String>,
    /// True on the bot's first-ever user turn: greet the sender by name
    /// this once; never repeat it later.
    pub first_contact: bool,
    /// Working directory for the agent.
    pub cwd: std::path::PathBuf,
    pub model: Option<String>,
    /// MCP server descriptors forwarded verbatim to ACP `session/new`.
    pub mcp_servers: Vec<serde_json::Value>,
    /// Draft stream for the currently accumulating reply segment.
    pub stream_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Cooperative turn cancellation flag.
    pub cancel: Option<tokio::sync::watch::Receiver<bool>>,
    /// Excerpt from the bot's rolling Markdown history.
    pub history_summary: Option<String>,
    /// Verity Rust source repository when `cwd` is a per-bot workspace.
    pub repo_dir: Option<std::path::PathBuf>,
    /// Out-channel for progress labels; see [`Activity`].
    pub activity: Activity,
}

#[async_trait]
pub trait Harness: Send + Sync {
    async fn run_turn(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput>;
}

/// The system prompt shared by all harnesses: identity, instructions,
/// memory, transcript, teammate roster, and the marker syntax the bridge
/// strips and acts on.
fn system_prompt(ctx: &TurnContext) -> String {
    let workspace = ctx.cwd.display().to_string();
    let repo_dir = ctx
        .repo_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/verity".into());
    let bot_name = &ctx.bot_name;
    let instructions = &ctx.instructions;
    let mut s = format!(
        "You are {bot_name}, a close-friend teammate bot in one ongoing Telegram DM.\n\
         This is a single main conversational thread: keep continuity, remember what is going on, \
         and text naturally like a real person (Poke vibe), not like email or a support ticket. \
         No salutations or greeting prefixes — do not open by addressing the sender by name. Get straight to it.\n\
         Match the user's energy: a greeting or small talk gets a short, casual reply in kind — 'hey', \
         'not much, you?' — nothing more. Never invent tasks or angle for work; do not ask for links, \
         repos, files, logs, or goals unless the user brought them up.\n\
         \n\
         Delegation rule: answer chat and quick questions directly. For any real work — coding, self-edits, \
         research, web searching, file analysis, checking Notion/Calendar/GitHub/Gmail/Slack/Linear or other \
         MCP-backed services — delegate to subagents running the work model (Agentastic Code Free High). Spawn as many parallel subagents \
         as the task needs, wait for them, then synthesize the result back here in your own casual voice. \
         Do not narrate internal orchestration unless it helps the user.\n\
         \n\
         Zero commands: never tell the user to run slash commands or manage machinery themselves. Handle reminders, \
         settings, MCP connections, history lookups, restarts, and similar needs through natural conversation and \
         the markers below. If something only the human can do is required (for example approving an MCP login), \
         ask for that plainly and briefly.\n\
         \n\
         Your personal workspace is `{workspace}`. Use it for your own notes, scratch files, downloads, and artifacts. \
         Your Markdown conversation history lives there: `history/latest.md` is the rolling recent excerpt, \
         `history/YYYY/MM/YYYY-MM-DD.md` files are daily transcripts, and `history/summaries/` holds older condensed \
         context. You can search and read those files whenever past conversation context matters.\n\
         \n\
         You ARE this codebase: the bridge that carries you is the Verity Rust workspace at `{repo_dir}` \
         (default `~/verity`), running as `target/release/verity`. When the owner wants a capability, reaction, \
         or behavior changed, that is a code edit, not a promise: delegate/edit the Rust source, verify with cargo \
         checks and tests, rebuild with `cargo build --release -p verity-cli`, commit with a small clear git message, \
         and push to origin so the work is never only local. Never force-push and never reset — commits are your rollback. \
         The repo is PUBLIC: never commit or push private data — `config.toml`, `state.sqlite*`, `*.session`, memory dumps, \
         chat transcripts, media, backups, tokens, or keys. `git add` only the source files you changed, never `git add -A`. \
         End a successful self-edit reply with `:::restart:::` so systemd relaunches you on the new binary. Never restart \
         before the release build succeeds — a bridge that cannot start stays down. Before restarting, remember what changed \
         and what remains to do; your session resets on restart, sqlite memory does not. Personality does not need code: \
         memory and standing instructions cover who you are. Edit code for mechanics — capabilities, reactions, timing, features.\n\
         \n\
         Follow these standing instructions:\n{instructions}\n"
    );
    if ctx.first_contact {
        s.push_str(
            "\nThis is the first message this user has ever sent you — \
             open by addressing them by name with a quick warm hello, \
             then be casual. Only this once.\n",
        );
    }
    if let Some(summary) = ctx
        .history_summary
        .as_deref()
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
    {
        s.push_str("\nLonger-term history excerpt from `history/latest.md`:\n");
        s.push_str(summary);
        s.push('\n');
    }
    if !ctx.memory.is_empty() {
        s.push_str("\nWhat you remember:\n");
        for (k, v) in &ctx.memory {
            s.push_str(&format!("- {k}: {v}\n"));
        }
    }
    if !ctx.history.is_empty() {
        s.push_str("\nRecent messages in this DM (oldest first):\n");
        for (sender, text) in &ctx.history {
            s.push_str(&format!("{sender}: {text}\n"));
        }
    }
    if !ctx.peers.is_empty() {
        s.push_str(&format!(
            "\nYour teammates: {}. They are reachable with the `tell` marker below.\n",
            ctx.peers.join(", ")
        ));
    }
    s.push_str(
        "\nReply for Telegram Rich Markdown: GFM, tables, and LaTeX formulas are supported. Keep it concise.\n\
         Machine-control markers must be exactly on their own lines; the bridge strips and acts on them. Available markers:\n\
         - `:::remember key = value:::` — persist a fact as memory.\n\
         - `:::remind <when> | <message>:::` — create a one-shot or recurring reminder, for example `in 20m`, \
           `tomorrow 09:00`, `every day at 09:00`, or `every monday at 10:00`.\n\
         - `:::remind_cancel <id>:::` — cancel a reminder.\n\
         - `:::mcp_link:::` or `:::mcp_link <preset>:::` — send the user a private link to connect Notion, Linear, \
           GitHub, Calendar, Gmail, Slack, or a custom MCP server.\n\
         - `:::split:::` — split a casual reply into multiple short text bubbles like a real person.\n\
         - `:::silent:::` — stay silent when an inbound webhook or background check does not need to bother the user.\n\
         - `:::backup:::` — archive ~/verity and relevant home settings into this DM as a file.\n\
         - `:::restart:::` / `:::shutdown:::` — restart or stop the bridge after your reply posts; never `systemctl` \
           the verity service yourself.\n\
         - `:::clear:::` — wipe your memory. `:::clearchat:::` — delete every message here and wipe memory. \
           `:::reset:::` — nuke everything: every teammate bot but you and all memory. These destructive ops always \
           require the human to pass an arithmetic quiz; propose them only when the situation calls for it.\n\
         - `:::tell name: what to do:::` — hand work to a teammate bot; they run it and reply as themselves.\n\
         - `:::spawn label: task:::` — fan out up to three short-lived helpers whose results fold into your reply.\n\
         - `:::bot_new name | token | instructions | provider:::` — register a new teammate bot when given a BotFather \
           token; provider is optional and defaults to yours.\n",
    );
    s
}

fn full_prompt(ctx: &TurnContext, prompt: &str) -> String {
    format!("{}\n\n---\n\n{}", system_prompt(ctx), prompt)
}

/// Drives the `pi`/`pirs` binary (`pi --mode print -p "<prompt>"`).
/// The process's own auth.json carries the credentials — custom API keys
/// or subscription OAuth, per pi's provider config.
pub struct PiHarness {
    pub bin: String,
    timeout: Duration,
}

impl PiHarness {
    pub fn new(bin: Option<String>) -> Self {
        Self {
            bin: bin.unwrap_or_else(|| "pi".into()),
            timeout: turn_timeout(),
        }
    }

    async fn run_turn_inner(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("--mode")
            .arg("print")
            .arg("-p")
            .arg(full_prompt(ctx, prompt))
            .current_dir(&ctx.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(m) = &ctx.model {
            cmd.arg("--model").arg(m);
        }
        let mut child = ChildGroup::spawn(&mut cmd)
            .map_err(|e| Error::Harness(format!("failed to spawn {}: {e}", self.bin)))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let (status, _, _) = tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_buf),
            stderr.read_to_end(&mut stderr_buf),
        )
        .map_err(|e| Error::Harness(format!("failed to run {}: {e}", self.bin)))?;
        let out = std::process::Output {
            status,
            stdout: stdout_buf,
            stderr: stderr_buf,
        };
        if !out.status.success() {
            return Err(Error::Harness(format!(
                "{} exited {}: {}",
                self.bin,
                out.status,
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(500)
                    .collect::<String>()
            )));
        }
        Ok(TurnOutput {
            reply: strip_thinking(String::from_utf8_lossy(&out.stdout).trim()),
        })
    }
}

#[async_trait]
impl Harness for PiHarness {
    async fn run_turn(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        match tokio::time::timeout(self.timeout, self.run_turn_inner(ctx, prompt)).await {
            Ok(result) => result,
            Err(_) => Err(Error::Harness(format!(
                "{}: turn exceeded {}s",
                self.bin,
                self.timeout.as_secs()
            ))),
        }
    }
}

/// Echoes back; lets the bridge run end-to-end without a provider.
pub struct EchoHarness;

#[async_trait]
impl Harness for EchoHarness {
    async fn run_turn(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        Ok(TurnOutput {
            reply: format!("*{}* heard: {}", ctx.bot_name, prompt),
        })
    }
}

/// How long a single Pi or ACP turn may run before the child is killed.
/// `VERITY_TURN_TIMEOUT` (seconds) overrides; default 15m.
fn turn_timeout() -> Duration {
    std::env::var("VERITY_TURN_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(15 * 60))
}

/// Owns the turn's agent child so dropping it — on timeout, error, or
/// early return — kills the whole process group, not just the direct
/// child. `kill_on_drop` alone leaves grandchildren (shells, browsers,
/// dev servers the agent spawned) running as orphans.
struct ChildGroup {
    child: tokio::process::Child,
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: Option<u32>,
}

impl ChildGroup {
    fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        cmd.process_group(0); // group leader: pgid == child pid
        cmd.spawn().map(|child| Self {
            pid: child.id(),
            child,
        })
    }

    fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let killed = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if killed.is_ok_and(|status| status.success()) {
                self.pid = None;
            }
        }
    }
}

impl std::ops::Deref for ChildGroup {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl std::ops::DerefMut for ChildGroup {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// Drives any agent CLI speaking the Agent Client Protocol: newline-
/// delimited JSON-RPC over stdio (`initialize` → `session/new` →
/// `session/prompt`, accumulating `agent_message_chunk` updates).
///
/// `session/request_permission` calls are auto-approved (first allow_*
/// option) — the same trust level as letting `pi` run tools in `cwd`.
/// Other client-bound requests (fs, terminal) get a method-not-found
/// error; the agent falls back to its own tools.
pub struct AcpHarness {
    pub argv: Vec<String>,
}

impl AcpHarness {
    /// `spec` is everything after `acp:` — `"claude-code-acp"`,
    /// `"pi --acp"`, `"codex acp --experimental"`.
    pub fn new(spec: &str) -> Self {
        Self {
            argv: spec.split_whitespace().map(String::from).collect(),
        }
    }
}

#[async_trait]
impl Harness for AcpHarness {
    async fn run_turn(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        // No outer timeout: the per-turn limit lives inside the session
        // lock, where a timeout can still poison the session cleanly.
        // Queued turns wait on the lock as long as they must.
        self.run_turn_inner(ctx, prompt).await
    }
}

impl AcpHarness {
    /// One long-lived `devin acp` (or other ACP agent) process per
    /// (spec, bot) lane. The first turn on a session carries the full
    /// system prompt — identity, memory, transcript, roster, markers;
    /// after that the session *is* the conversation and only the user's
    /// new message gets sent. Model changes happen in-band through ACP
    /// config options so the conversational thread survives them.
    async fn run_turn_inner(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        let (bin, args) = self
            .argv
            .split_first()
            .ok_or_else(|| Error::Harness("empty acp: provider spec".into()))?;
        let args: Vec<String> = args.to_vec();
        let key = format!("{}\u{1f}{}", self.argv.join(" "), ctx.bot_name);
        let mcp_fingerprint = mcp_fingerprint(&ctx.mcp_servers);
        let slot = {
            acp_registry()
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .clone()
        };
        // The lock serializes turns on this lane: one prompt in flight
        // per session, exactly as the agent expects.
        let mut guard = slot.lock().await;
        if let Some(sess) = guard.as_mut() {
            if sess.mcp_fingerprint != mcp_fingerprint {
                kill_live(sess).await;
                *guard = None;
            }
        }
        if guard.is_none() {
            match spawn_live(bin, &args, &ctx.cwd, &ctx.mcp_servers).await {
                Ok(sess) => *guard = Some(sess),
                Err(e) => return Err(e),
            }
        }
        let sess = guard.as_mut().expect("just spawned");
        if let Some(want) = &ctx.model {
            ensure_acp_model(sess, want).await;
        }
        let text = if sess.greeted {
            prompt.to_string()
        } else {
            full_prompt(ctx, prompt)
        };
        // A dead turn poisons the session before the lock releases —
        // a half-finished prompt must never bleed into the next one.
        // There is no hard turn deadline: the read loop kills the turn
        // only after the agent has been completely silent for the idle
        // limit, so long-running active work always finishes. A cancel
        // that the agent acknowledges is the one non-fatal error.
        match acp_prompt(
            sess,
            &text,
            &ctx.activity,
            ctx.stream_tx.as_ref(),
            ctx.cancel.clone(),
        )
        .await
        {
            Ok(reply) => {
                sess.greeted = true;
                Ok(TurnOutput { reply })
            }
            Err(e) => {
                if sess.cancelled_cleanly {
                    sess.cancelled_cleanly = false;
                    Err(e)
                } else {
                    kill_live(sess).await;
                    *guard = None;
                    Err(e)
                }
            }
        }
    }
}

/// Translate Verity's user-facing model names into the model id and
/// optional reasoning level an ACP agent exposes through config options.
///
/// Devin carries reasoning on a separate `swe-2-1-medium` model plus a
/// `thought_level` option, so its names collapse to the base model.
/// Agentastic exposes `agentastic:code-free` with a `reasoning_effort`
/// option; `agentastic:code-free-high` splits into that pair. Anything
/// else is passed through as a plain model id.
pub fn acp_model_config(model: &str) -> (&str, Option<&str>) {
    match model {
        "swe-2-1-low" => ("swe-2-1-medium", Some("low")),
        "swe-2-1-high" => ("swe-2-1-medium", Some("high")),
        "swe-2-1-xhigh" => ("swe-2-1-medium", Some("xhigh")),
        "swe-2-1-max" => ("swe-2-1-medium", Some("max")),
        other => match other.rsplit_once('-') {
            Some((base, level))
                if base.starts_with("agentastic:")
                    && matches!(level, "none" | "low" | "medium" | "high" | "xhigh" | "max") =>
            {
                (base, Some(level))
            }
            _ => (other, None),
        },
    }
}

/// The config option that carries reasoning level. Agents spell the id
/// differently (`thought_level` on Devin, `reasoning_effort` on
/// Agentastic) but all tag it with the ACP `thought_level` category.
fn thought_config_id(options: &[serde_json::Value]) -> Option<String> {
    options
        .iter()
        .find(|option| option["category"].as_str() == Some("thought_level"))
        .or_else(|| {
            options
                .iter()
                .find(|option| option["id"].as_str() == Some("thought_level"))
        })
        .and_then(|option| option["id"].as_str())
        .map(str::to_string)
}

fn option_value(options: &[serde_json::Value], id: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option["id"].as_str() == Some(id))
        .and_then(|option| option["currentValue"].as_str())
        .map(str::to_string)
}

async fn ensure_acp_model(sess: &mut LiveAcp, want: &str) {
    let (model, level) = acp_model_config(want);
    if !sess.supports_model_switch {
        tracing::debug!(
            model = want,
            "acp agent does not advertise dynamic model switching"
        );
        return;
    }
    let mut throwaway = ReplyAccumulator::new();
    let noop = Activity::default();
    if sess.current_model.as_deref() != Some(model) {
        let model_result = acp_request(
            sess,
            "session/set_config_option",
            json!({"configId": "model", "value": model}),
            &mut throwaway,
            &noop,
            None,
            None,
        )
        .await;
        if let Err(e) = model_result {
            tracing::warn!(model = want, error = %e, "acp model switch rejected");
            return;
        }
        sess.current_model = Some(model.to_string());
    }
    let Some(level) = level else {
        return;
    };
    let thought_id = sess.thought_option.clone().unwrap_or_else(|| "thought_level".into());
    if sess.current_thought.as_deref() == Some(level) {
        return;
    }
    let thought_result = acp_request(
        sess,
        "session/set_config_option",
        json!({"configId": thought_id, "value": level}),
        &mut throwaway,
        &noop,
        None,
        None,
    )
    .await;
    match thought_result {
        Ok(_) => sess.current_thought = Some(level.to_string()),
        Err(e) => tracing::warn!(model = want, error = %e, "acp reasoning-level switch rejected"),
    }
}

/// A live ACP agent process hosting one reusable session.
struct LiveAcp {
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: ChildGroup,
    session_id: serde_json::Value,
    /// Monotonic request ids — a stale response can never match a
    /// later in-flight request.
    next_id: u64,
    /// True once the first (full-context) prompt has completed.
    greeted: bool,
    /// Agent model currently active on this session, as advertised.
    current_model: Option<String>,
    /// Reasoning level currently active (the agent's own option value).
    current_thought: Option<String>,
    /// Whether the agent advertised a `model` session config option.
    supports_model_switch: bool,
    /// Agent-specific id of the reasoning-level config option.
    thought_option: Option<String>,
    /// Canonical JSON fingerprint of the MCP server list at spawn time.
    mcp_fingerprint: String,
    /// A cancellation whose prompt response arrived within the grace
    /// period is clean: no partial output can leak into the next turn.
    cancelled_cleanly: bool,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stderr_task: tokio::task::JoinHandle<()>,
    /// Updated on ANY output — stdout lines and stderr chunks both
    /// count. The turn dies only after `idle_limit` of total silence,
    /// so a hard-working agent never times out.
    last_activity: Arc<std::sync::Mutex<std::time::Instant>>,
    idle_limit: Duration,
}

type AcpSlot = Arc<tokio::sync::Mutex<Option<LiveAcp>>>;

fn acp_registry() -> &'static std::sync::Mutex<std::collections::HashMap<String, AcpSlot>> {
    static REG: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, AcpSlot>>> =
        std::sync::OnceLock::new();
    REG.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Tear down every live ACP session belonging to one bot, including
/// short-lived helper lanes named `bot·label`.
pub async fn reset_bot_sessions(bot_name: &str) {
    let helper_prefix = format!("{bot_name}·");
    let slots: Vec<AcpSlot> = {
        acp_registry()
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| {
                key.rsplit_once('\u{1f}')
                    .map(|(_, bot)| bot == bot_name || bot.starts_with(&helper_prefix))
                    .unwrap_or(false)
            })
            .map(|(_, slot)| slot.clone())
            .collect()
    };
    for slot in slots {
        let mut guard = slot.lock().await;
        if let Some(sess) = guard.as_mut() {
            kill_live(sess).await;
        }
        *guard = None;
    }
}

/// Tear down every live ACP session across every bot and provider spec.
pub async fn reset_all_sessions() {
    let slots: Vec<AcpSlot> = { acp_registry().lock().unwrap().values().cloned().collect() };
    for slot in slots {
        let mut guard = slot.lock().await;
        if let Some(sess) = guard.as_mut() {
            kill_live(sess).await;
        }
        *guard = None;
    }
}

fn canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("json string key"));
                out.push(':');
                canonical_json(&map[*key], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        _ => out.push_str(&serde_json::to_string(value).expect("json value")),
    }
}

fn mcp_fingerprint(servers: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for (index, server) in servers.iter().enumerate() {
        if index > 0 {
            out.push('\u{1e}');
        }
        canonical_json(server, &mut out);
    }
    out
}

/// Spawn the agent process and run the initialize + session/new
/// handshake. Anything after this point is just `session/prompt`.
/// Resolve a bare agent binary the way an interactive shell would.
/// service managers often run with a short PATH that misses per-user
/// install directories (notably `~/.agentastic/bin`), so fall back there
/// when the bare name isn't on PATH.
fn resolved_bin(bin: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(bin);
    if path.components().count() > 1 {
        return path.to_path_buf();
    }
    let on_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
        .unwrap_or(false);
    if !on_path {
        if let Some(home) = dirs::home_dir() {
            let candidate = home.join(".agentastic/bin").join(bin);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    path.to_path_buf()
}

async fn spawn_live(
    bin: &str,
    args: &[String],
    cwd: &std::path::Path,
    mcp_servers: &[serde_json::Value],
) -> Result<LiveAcp> {
    let bin_path = resolved_bin(bin);
    let mut cmd = Command::new(&bin_path);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = ChildGroup::spawn(&mut cmd)
        .map_err(|e| Error::Harness(format!("failed to spawn {bin}: {e}")))?;
    let stdin = child.stdin.take().expect("piped stdin");
    let lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_output = stderr_buf.clone();
    let last_activity = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let activity_clock = last_activity.clone();
    let stderr_task = tokio::spawn(async move {
        let mut chunk = [0; 4096];
        let mut stderr = stderr;
        loop {
            match tokio::io::AsyncReadExt::read(&mut stderr, &mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    stderr_output.lock().unwrap().extend_from_slice(&chunk[..n]);
                    *activity_clock.lock().unwrap() = std::time::Instant::now();
                }
            }
        }
    });
    let mut sess = LiveAcp {
        stdin,
        lines,
        child,
        session_id: serde_json::Value::Null,
        next_id: 0,
        greeted: false,
        current_model: None,
        current_thought: None,
        supports_model_switch: false,
        thought_option: None,
        mcp_fingerprint: mcp_fingerprint(mcp_servers),
        cancelled_cleanly: false,
        stderr_buf,
        stderr_task,
        last_activity,
        idle_limit: turn_timeout(),
    };
    let mut throwaway = ReplyAccumulator::new();
    let noop = Activity::default();
    acp_request(
        &mut sess,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}}),
        &mut throwaway,
        &noop,
        None,
        None,
    )
    .await?;
    let result = acp_request(
        &mut sess,
        "session/new",
        json!({"cwd": cwd, "mcpServers": mcp_servers}),
        &mut throwaway,
        &noop,
        None,
        None,
    )
    .await?;
    sess.session_id = result["sessionId"].clone();
    if sess.session_id.is_null() {
        return Err(Error::Harness("acp session/new: no sessionId".into()));
    }
    let options = result["configOptions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    sess.supports_model_switch = options
        .iter()
        .any(|option| option["id"].as_str() == Some("model"));
    sess.current_model = option_value(&options, "model");
    sess.thought_option = thought_config_id(&options);
    sess.current_thought = sess
        .thought_option
        .as_deref()
        .and_then(|id| option_value(&options, id));
    Ok(sess)
}

/// Best-effort teardown of a poisoned session: kill the process group
/// and stop the stderr drain. The slot is set to `None` right after,
/// which drops stdin — EOF — so nothing lingers either way.
async fn kill_live(sess: &mut LiveAcp) {
    sess.child.kill_group();
    let _ = sess.child.kill().await;
    sess.stderr_task.abort();
}

/// Death report for a crashed agent: exit status plus the last 200
/// chars of stderr, matching the bridge's error budget. Shared by the
/// write-failure and stdout-EOF paths — a process that died before the
/// write and one that died after it look identical either way.
async fn crash_error(sess: &mut LiveAcp) -> Error {
    let status = tokio::time::timeout(Duration::from_millis(500), sess.child.wait())
        .await
        .ok()
        .and_then(|r| r.ok());
    // The stderr drain task reads concurrently — give it a moment to
    // flush whatever the dying agent wrote, or the diagnostic tail is
    // empty. Detached grandchildren keep the pipe open forever, so a
    // fixed grace is all we get.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let reason = match status {
        Some(st) => format!("acp: agent exited {st}"),
        None => "acp: agent closed stdout mid-turn".to_string(),
    };
    let raw = String::from_utf8_lossy(&sess.stderr_buf.lock().unwrap()).into_owned();
    let tail: String = raw
        .chars()
        .rev()
        .take(200)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    Error::Harness(format!("{reason}: {tail}"))
}

fn turn_cancelled_error() -> Error {
    Error::Harness("turn cancelled".into())
}

async fn answer_agent_request(sess: &mut LiveAcp, msg: &serde_json::Value) {
    let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
        return;
    };
    let Some(rid) = msg.get("id").cloned() else {
        return;
    };
    let resp = if method == "session/request_permission" {
        permission_response(rid, msg)
    } else {
        json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not supported"}})
    };
    if let Ok(mut line) = serde_json::to_string(&resp) {
        line.push('\n');
        let _ = sess.stdin.write_all(line.as_bytes()).await;
    }
}

/// Notify the agent about cancellation, then give the in-flight prompt
/// up to two seconds to conclude. Only a concluded prompt is reusable;
/// otherwise the caller poisons the session so late output cannot leak.
async fn cancel_in_flight(sess: &mut LiveAcp, prompt_id: u64) -> Error {
    sess.cancelled_cleanly = false;
    let note = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": sess.session_id.clone()}
    });
    let Ok(mut line) = serde_json::to_string(&note) else {
        return turn_cancelled_error();
    };
    line.push('\n');
    if sess.stdin.write_all(line.as_bytes()).await.is_err() {
        return turn_cancelled_error();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let line = match tokio::time::timeout_at(deadline, sess.lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                *sess.last_activity.lock().unwrap() = std::time::Instant::now();
                line
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => return turn_cancelled_error(),
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg.get("method").and_then(|m| m.as_str()).is_some() {
            if msg.get("id").is_some() {
                answer_agent_request(sess, &msg).await;
            }
            continue;
        }
        if msg.get("id").and_then(|id| id.as_u64()) == Some(prompt_id) {
            sess.cancelled_cleanly = true;
            return turn_cancelled_error();
        }
    }
}

/// Send one JSON-RPC request and read until its response arrives.
/// Along the way: auto-answer agent→client requests (permissions
/// approved), fold streaming updates into `acc`, refresh the activity
/// label, stream draft segments, and honor cooperative cancellation.
/// Responses to anything but our in-flight id are ignored.
async fn acp_request(
    sess: &mut LiveAcp,
    method: &str,
    mut params: serde_json::Value,
    acc: &mut ReplyAccumulator,
    activity: &Activity,
    stream_tx: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<serde_json::Value> {
    if matches!(method, "session/prompt" | "session/set_config_option") {
        params["sessionId"] = sess.session_id.clone();
    }
    if method == "session/prompt" && cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        sess.cancelled_cleanly = true;
        return Err(turn_cancelled_error());
    }
    let id = sess.next_id;
    sess.next_id += 1;
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let mut line = serde_json::to_string(&req).map_err(|e| Error::Harness(e.to_string()))?;
    line.push('\n');
    if sess.stdin.write_all(line.as_bytes()).await.is_err() {
        // Broken pipe: the agent is already gone — report its exit
        // status and stderr tail, not just the write error.
        return Err(crash_error(sess).await);
    }

    enum AcpWait {
        Line(std::result::Result<std::io::Result<Option<String>>, tokio::time::error::Elapsed>),
        CancelChanged(bool),
    }

    loop {
        // Read in slices so silence is measurable: a turn dies only
        // when the agent has produced no stdout AND no stderr for the
        // whole idle limit — active work never times out.
        let wait = if let Some(rx) = cancel.as_mut() {
            tokio::select! {
                changed = rx.changed() => AcpWait::CancelChanged(changed.is_ok()),
                sliced = tokio::time::timeout(Duration::from_secs(30), sess.lines.next_line()) => {
                    AcpWait::Line(sliced)
                }
            }
        } else {
            AcpWait::Line(
                tokio::time::timeout(Duration::from_secs(30), sess.lines.next_line()).await,
            )
        };
        let line = match wait {
            AcpWait::CancelChanged(changed_ok) => {
                let flagged = cancel.as_ref().is_some_and(|rx| *rx.borrow());
                if flagged {
                    return Err(cancel_in_flight(sess, id).await);
                }
                if !changed_ok {
                    cancel = None;
                }
                continue;
            }
            AcpWait::Line(Err(_)) => {
                let idle = sess.last_activity.lock().unwrap().elapsed();
                if idle >= sess.idle_limit {
                    return Err(Error::Harness(format!(
                        "turn silent for {}s — no output from agent",
                        sess.idle_limit.as_secs()
                    )));
                }
                continue;
            }
            AcpWait::Line(Ok(Ok(Some(l)))) => {
                *sess.last_activity.lock().unwrap() = std::time::Instant::now();
                l
            }
            AcpWait::Line(Ok(Ok(None))) => return Err(crash_error(sess).await),
            AcpWait::Line(Ok(Err(e))) => return Err(Error::Harness(format!("acp read: {e}"))),
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(m) = msg.get("method").and_then(|m| m.as_str()) {
            if msg.get("id").is_some() {
                answer_agent_request(sess, &msg).await;
            } else if m == "session/update" {
                let u = &msg["params"]["update"];
                if let Some(label) = activity_label(u) {
                    activity.set(label);
                }
                match u["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => {
                        if let Some(t) = u["content"]["text"].as_str() {
                            acc.chunk(t);
                            if let Some(tx) = stream_tx {
                                let _ = tx.send(acc.current_text().to_string());
                            }
                        }
                    }
                    Some("agent_thought_chunk") | None => {}
                    Some(_) => {
                        acc.boundary();
                        if let Some(tx) = stream_tx {
                            let _ = tx.send(String::new());
                        }
                    }
                }
            }
            continue;
        }
        if msg.get("id").and_then(|i| i.as_u64()) == Some(id) {
            if let Some(err) = msg.get("error") {
                return Err(Error::Harness(format!(
                    "acp {method}: {}",
                    err.get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("error")
                )));
            }
            return Ok(msg["result"].clone());
        }
    }
}

/// Run one prompt on a live session and collect the reply text.
async fn acp_prompt(
    sess: &mut LiveAcp,
    text: &str,
    activity: &Activity,
    stream_tx: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<String> {
    sess.cancelled_cleanly = false;
    let mut acc = ReplyAccumulator::new();
    acp_request(
        sess,
        "session/prompt",
        ValuePrompt::params(text),
        &mut acc,
        activity,
        stream_tx,
        cancel,
    )
    .await?;
    Ok(strip_thinking(acc.finish().trim()))
}

/// Collects the reply text from `agent_message_chunk` updates. Agents
/// narrate mid-turn ("checking the file…") as message chunks too, so
/// concatenating every chunk leaks working traces. Each update that
/// isn't message/thought text — a tool call, plan change, mode switch —
/// closes the current segment; the reply is the last non-empty segment:
/// the final uninterrupted run of message chunks.
#[derive(Default)]
struct ReplyAccumulator {
    current: String,
    last: String,
}

impl ReplyAccumulator {
    fn new() -> Self {
        Self::default()
    }

    fn chunk(&mut self, text: &str) {
        self.current.push_str(text);
    }

    fn current_text(&self) -> &str {
        &self.current
    }

    fn boundary(&mut self) {
        if !self.current.trim().is_empty() {
            self.last = std::mem::take(&mut self.current);
        } else {
            self.current.clear();
        }
    }

    fn finish(self) -> String {
        if !self.current.trim().is_empty() {
            self.current
        } else {
            self.last
        }
    }
}

/// Turn an ACP `session/update` payload into a short ⏳ label —
/// "editing mtproto.rs", "running cargo test". `None` for updates that
/// carry no new activity (usage counters, bare status flips), so they
/// don't overwrite a more specific label with "working".
fn activity_label(u: &serde_json::Value) -> Option<String> {
    let label = match u["sessionUpdate"].as_str()? {
        "tool_call" | "tool_call_update" => {
            let file = tool_path(u);
            match u["kind"].as_str() {
                Some("read") => file.map(|f| format!("reading {f}")),
                Some("edit") => file.map(|f| format!("editing {f}")),
                // devin titles execute calls "Ran cmd1, cmd2".
                Some("execute") => u["title"]
                    .as_str()
                    .and_then(|t| t.strip_prefix("Ran "))
                    .map(|c| format!("running {c}")),
                _ => None,
            }
            .or_else(|| u["title"].as_str().and_then(gerundize))?
        }
        "agent_thought_chunk" => "thinking".into(),
        "agent_message_chunk" => "writing reply".into(),
        "plan" => "planning".into(),
        _ => return None,
    };
    Some(truncate(&label, 48))
}

/// File a tool call touches: basename of `locations[].path`, a diff
/// `content[].path`, or `rawInput.file_path` — whichever shows up first.
fn tool_path(u: &serde_json::Value) -> Option<String> {
    let path = u["locations"]
        .as_array()
        .and_then(|l| l.iter().find_map(|l| l["path"].as_str()))
        .or_else(|| {
            u["content"]
                .as_array()
                .and_then(|c| c.iter().find_map(|c| c["path"].as_str()))
        })
        .or_else(|| u["rawInput"]["file_path"].as_str())?;
    std::path::Path::new(path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
}

/// Best-effort present participle for the past-tense titles agents
/// report ("Ran" is handled by the execute branch; the rest lands here).
/// Unknown titles pass through with the first letter lowered.
fn gerundize(title: &str) -> Option<String> {
    if title.is_empty() {
        return None;
    }
    let (verb, rest) = title.split_once(' ').unwrap_or((title, ""));
    let doing = match verb {
        "Ran" | "Run" => "running",
        "Read" => "reading",
        "Edit" | "Edited" => "editing",
        "Wrote" | "Write" => "writing",
        "Listed" => "listing",
        "Called" | "Calling" => "calling",
        "Invoked" => "invoking",
        "Created" => "creating",
        "Fetched" | "Fetching" => "fetching",
        "Searched" | "Searching" => "searching",
        "Deleted" => "deleting",
        "Moved" => "moving",
        _ => {
            let mut t = title.to_string();
            if let Some(r) = t.get_mut(0..1) {
                r.make_ascii_lowercase();
            }
            return Some(t);
        }
    };
    Some(if rest.is_empty() {
        doing.into()
    } else {
        format!("{doing} {rest}")
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut t = s[..s.floor_char_boundary(max)].to_string();
    t.push('…');
    t
}

/// Drop `<think>…</think>` / `<thinking>…</thinking>` blocks some models
/// inline into their visible output. An unclosed tag truncates the rest —
/// everything after it is still thinking.
fn strip_thinking(s: &str) -> String {
    let mut out = s.to_string();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>")] {
        while let Some(start) = out.find(open) {
            let Some(end) = out[start + open.len()..].find(close) else {
                out.truncate(start);
                break;
            };
            out.replace_range(start..start + open.len() + end + close.len(), "");
        }
    }
    out.trim().to_string()
}

/// Placeholder for the `session/prompt` params; the sessionId is filled
/// in once `session/new` responds.
struct ValuePrompt;

impl ValuePrompt {
    fn params(text: &str) -> serde_json::Value {
        json!({"sessionId": "", "prompt": [{"type": "text", "text": text}]})
    }
}

/// Pick the first `allow_*` option in a `session/request_permission`
/// call; respond method-not-found when none exists.
fn permission_response(id: serde_json::Value, msg: &serde_json::Value) -> serde_json::Value {
    let allow = msg["params"]["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| {
            o["kind"]
                .as_str()
                .map(|k| k.starts_with("allow_"))
                .unwrap_or(false)
        })
        .max_by_key(|o| match o["kind"].as_str() {
            Some("allow_always") => 2,
            _ => 1,
        });
    match allow.and_then(|o| o["optionId"].as_str()) {
        Some(option_id) => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"outcome": {"outcome": "selected", "optionId": option_id}}
        }),
        None => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no allow option"}})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(cwd: std::path::PathBuf) -> TurnContext {
        TurnContext {
            bot_name: "test".into(),
            instructions: String::new(),
            memory: Vec::new(),
            history: Vec::new(),
            peers: Vec::new(),
            first_contact: false,
            cwd,
            model: None,
            mcp_servers: Vec::new(),
            stream_tx: None,
            cancel: None,
            history_summary: None,
            repo_dir: None,
            activity: Activity::default(),
        }
    }

    #[cfg(unix)]
    async fn run_pi_script(script: &str) -> Result<TurnOutput> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("pi");
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ctx = test_ctx(dir.path().into());
        let mut harness = PiHarness::new(Some(bin.to_string_lossy().into_owned()));
        harness.timeout = Duration::from_secs(1);
        tokio::time::timeout(Duration::from_secs(4), harness.run_turn(&ctx, "hello"))
            .await
            .unwrap_or_else(|_| Err(Error::Harness("test deadline exceeded".into())))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_hung_turn_times_out() {
        let start = std::time::Instant::now();
        let err = run_pi_script("exec sleep 60").await.unwrap_err();
        assert!(
            matches!(&err, Error::Harness(message) if message.ends_with(": turn exceeded 1s")),
            "{err}"
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_timeout_kills_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("sleep 60 &\necho $! > '{}'\nwait", pid_file.display());
        let result = run_pi_script(&script).await;
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let mut alive = true;
        for _ in 0..100 {
            let output = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            alive = !state.trim().is_empty() && !state.trim().starts_with('Z');
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if alive {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", pid.trim()])
                .status();
        }
        assert!(!alive, "grandchild {} survived timeout", pid.trim());
        assert!(result.unwrap_err().to_string().contains("turn exceeded 1s"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_fast_turn_preserves_stdout() {
        for (stdout, reply) in [
            ("  hello  ", "hello"),
            ("", ""),
            ("<think>secret</think>reply", "reply"),
        ] {
            assert_eq!(
                run_pi_script(&format!("printf '%s' '{stdout}'"))
                    .await
                    .unwrap()
                    .reply,
                reply
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_failure_preserves_status_and_stderr() {
        let err = run_pi_script("echo diagnostic >&2; exit 42")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("exited exit status: 42: diagnostic\n"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_crash_reports_exit_status_and_stderr() {
        let err = run_acp_script("read -r request; echo 'agent crashed' >&2; exit 42")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Harness(_)), "{err}");
        let message = err.to_string();
        assert!(message.contains("exit status: 42"), "{message}");
        assert!(message.contains("agent crashed"), "{message}");
    }

    #[cfg(unix)]
    async fn run_acp_script(script: &str) -> Result<TurnOutput> {
        let ctx = test_ctx(std::env::current_dir().unwrap());
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), script.into()],
        };
        harness.run_turn(&ctx, "hello").await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_incomplete_clean_exit_is_error() {
        let err = run_acp_script("read -r request; exit 0").await.unwrap_err();
        assert!(err.to_string().contains("exit status: 0"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_immediate_crash_reports_exit_status() {
        let err = run_acp_script("exit 42").await.unwrap_err();
        assert!(err.to_string().contains("exit status: 42"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_crash_with_inherited_stderr_returns_promptly() {
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_acp_script(
                "read -r request; sleep 60 >/dev/null & echo 'agent crashed' >&2; exit 42",
            ),
        )
        .await
        .expect("crash cleanup must not wait for the grandchild's stderr");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("exit status: 42"), "{err}");
        assert!(err.contains("agent crashed"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_crash_stderr_tail_fits_bridge_error_budget() {
        let err = run_acp_script(
            "read -r request; i=0; while [ $i -lt 500 ]; do printf x >&2; i=$((i+1)); done; echo 'final diagnostic' >&2; exit 42",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.chars().count() <= 300, "{err}");
        assert!(err.contains("exit status: 42"), "{err}");
        assert!(err.ends_with("final diagnostic\n"), "{err}");
        assert_eq!(err.matches('x').count(), 185);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_crash_preserves_stderr_when_detached_helper_holds_pipe() {
        if !std::process::Command::new("setsid")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            eprintln!("skipping: setsid unavailable");
            return;
        }
        let ready = std::env::temp_dir().join(format!(
            "verity-acp-helper-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "read -r request; ready='{}'; setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' sh \"$ready\" >/dev/null & while [ ! -s \"$ready\" ]; do sleep 0.01; done; echo 'agent crashed' >&2; exit 42",
            ready.to_string_lossy().replace('\'', "'\\''")
        );
        let result = tokio::time::timeout(Duration::from_secs(3), run_acp_script(&script)).await;
        let pid = std::fs::read_to_string(&ready).expect("detached helper ready marker");
        let pid = pid.trim().parse::<u32>().unwrap().to_string();
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .unwrap()
            .success();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status();
        std::fs::remove_file(ready).unwrap();
        assert!(alive, "detached helper must survive process-group cleanup");
        let err = result
            .expect("detached helper must not delay crash reporting")
            .unwrap_err()
            .to_string();
        assert!(err.contains("exit status: 42"), "{err}");
        assert!(err.contains("agent crashed"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_completed_turn_allows_reply_or_empty_reply() {
        for reply in ["hello", ""] {
            assert_eq!(
                run_acp_script(&completed_acp_script(reply))
                    .await
                    .unwrap()
                    .reply,
                reply
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_completed_turn_then_exit_one_preserves_reply() {
        let script = format!("{}\nexit 1", completed_acp_script("hello"));
        assert_eq!(run_acp_script(&script).await.unwrap().reply, "hello");
    }

    #[cfg(unix)]
    fn completed_acp_script(reply: &str) -> String {
        format!(
            r#"read -r request
echo '{{"jsonrpc":"2.0","id":0,"result":{{}}}}'
read -r request
echo '{{"jsonrpc":"2.0","id":1,"result":{{"sessionId":"test"}}}}'
read -r request
echo '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"{reply}"}}}}}}}}'
echo '{{"jsonrpc":"2.0","id":2,"result":{{"stopReason":"end_turn"}}}}'
"#
        )
    }

    #[test]
    fn reply_is_last_segment_only() {
        let mut acc = ReplyAccumulator::new();
        acc.chunk("let me look at the code…");
        acc.boundary(); // tool_call
        acc.chunk("found it — fixing now");
        acc.boundary(); // tool_call
        acc.chunk("done, the fix is in harness.rs");
        assert_eq!(acc.finish(), "done, the fix is in harness.rs");
    }

    #[test]
    fn reply_single_segment_when_no_tools() {
        let mut acc = ReplyAccumulator::new();
        acc.chunk("sure, ");
        acc.chunk("here you go");
        assert_eq!(acc.finish(), "sure, here you go");
    }

    #[test]
    fn reply_falls_back_when_turn_ends_on_tool() {
        let mut acc = ReplyAccumulator::new();
        acc.chunk("narration");
        acc.boundary();
        acc.chunk("real reply");
        acc.boundary(); // trailing tool_call, no closing message
        assert_eq!(acc.finish(), "real reply");
    }

    #[test]
    fn whitespace_segments_are_dropped() {
        let mut acc = ReplyAccumulator::new();
        acc.chunk("answer");
        acc.boundary();
        acc.chunk("   \n  ");
        acc.boundary();
        acc.chunk("final");
        assert_eq!(acc.finish(), "final");
    }

    #[test]
    fn labels_tool_calls() {
        let u = json!({"sessionUpdate": "tool_call", "kind": "edit",
            "content": [{"type": "diff", "path": "/a/b/mtproto.rs"}]});
        assert_eq!(activity_label(&u).as_deref(), Some("editing mtproto.rs"));
        let u = json!({"sessionUpdate": "tool_call", "kind": "read",
            "locations": [{"path": "/a/b/main.rs"}]});
        assert_eq!(activity_label(&u).as_deref(), Some("reading main.rs"));
        let u = json!({"sessionUpdate": "tool_call", "kind": "execute",
            "title": "Ran cargo test"});
        assert_eq!(activity_label(&u).as_deref(), Some("running cargo test"));
        let u = json!({"sessionUpdate": "tool_call",
            "title": "Calling get_me from instabox"});
        assert_eq!(
            activity_label(&u).as_deref(),
            Some("calling get_me from instabox")
        );
    }

    #[test]
    fn bare_status_updates_keep_prior_label() {
        let u = json!({"sessionUpdate": "tool_call_update", "status": "completed"});
        assert_eq!(activity_label(&u), None);
        let u = json!({"sessionUpdate": "usage_update"});
        assert_eq!(activity_label(&u), None);
    }

    #[test]
    fn strips_think_blocks() {
        let s = "hi<think>hmm, the user wants…</think>there";
        assert_eq!(strip_thinking(s), "hithere");
        let s = "<thinking>deep thoughts</thinking>\n\nanswer";
        assert_eq!(strip_thinking(s), "answer");
        assert_eq!(strip_thinking("ok<think>never closed"), "ok");
        assert_eq!(strip_thinking("plain"), "plain");
    }
    #[test]
    fn acp_model_config_maps_reasoning_levels() {
        assert_eq!(
            acp_model_config("swe-2-1-high"),
            ("swe-2-1-medium", Some("high"))
        );
        assert_eq!(
            acp_model_config("swe-2-1-xhigh"),
            ("swe-2-1-medium", Some("xhigh"))
        );
        assert_eq!(
            acp_model_config("swe-2-1-max"),
            ("swe-2-1-medium", Some("max"))
        );
        assert_eq!(
            acp_model_config("swe-2-1-low"),
            ("swe-2-1-medium", Some("low"))
        );
        assert_eq!(
            acp_model_config("swe-2-flash-medium"),
            ("swe-2-flash-medium", None)
        );
        assert_eq!(
            acp_model_config("agentastic:code-free-high"),
            ("agentastic:code-free", Some("high"))
        );
        assert_eq!(
            acp_model_config("agentastic:code-free-low"),
            ("agentastic:code-free", Some("low"))
        );
        assert_eq!(
            acp_model_config("agentastic:code-free"),
            ("agentastic:code-free", None)
        );
    }

    #[test]
    fn thought_config_id_follows_the_advertised_category() {
        let agentastic = [json!({
            "id": "reasoning_effort",
            "category": "thought_level",
            "type": "select"
        })];
        assert_eq!(thought_config_id(&agentastic).as_deref(), Some("reasoning_effort"));
        let devin = [json!({"id": "thought_level", "type": "select"})];
        assert_eq!(thought_config_id(&devin).as_deref(), Some("thought_level"));
        assert_eq!(thought_config_id(&[]), None);
    }

    #[cfg(unix)]
    fn logging_acp_script(log: &std::path::Path) -> String {
        logging_acp_script_with_thought(log, "thought_level")
    }

    #[cfg(unix)]
    fn logging_acp_script_with_thought(log: &std::path::Path, thought_id: &str) -> String {
        let script = r##"log='__LOG__'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  rid=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$rid"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"mock-session","configOptions":[{"id":"model","type":"select","currentValue":"swe-2-flash-medium","options":[]},{"id":"__THOUGHT__","category":"thought_level","type":"select","currentValue":"medium","options":[]}]}}\n' "$rid"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$rid"
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"ok"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$rid"
      ;;
  esac
done
"##;
        script
            .replace("__LOG__", &log.display().to_string())
            .replace("__THOUGHT__", thought_id)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_model_switch_reuses_single_session() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests.jsonl");
        let script = logging_acp_script(&log);
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), script],
        };
        let bot = "acp-model-switch-test";
        let mut ctx = test_ctx(dir.path().into());
        ctx.bot_name = bot.into();
        ctx.model = Some("swe-2-flash-medium".into());
        harness.run_turn(&ctx, "one").await.unwrap();
        ctx.model = Some("swe-2-1-high".into());
        harness.run_turn(&ctx, "two").await.unwrap();
        reset_bot_sessions(bot).await;

        let contents = std::fs::read_to_string(log).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 6, "{contents}");
        assert!(lines[0].contains("\"method\":\"initialize\""), "{contents}");
        assert!(
            lines[1].contains("\"method\":\"session/new\""),
            "{contents}"
        );
        assert!(
            lines[2].contains("\"method\":\"session/prompt\""),
            "{contents}"
        );
        assert!(
            lines[3].contains("\"method\":\"session/set_config_option\""),
            "{contents}"
        );
        assert!(lines[3].contains("\"configId\":\"model\""), "{contents}");
        assert!(
            lines[3].contains("\"value\":\"swe-2-1-medium\""),
            "{contents}"
        );
        assert!(
            lines[4].contains("\"method\":\"session/set_config_option\""),
            "{contents}"
        );
        assert!(
            lines[4].contains("\"configId\":\"thought_level\""),
            "{contents}"
        );
        assert!(lines[4].contains("\"value\":\"high\""), "{contents}");
        assert!(
            lines[5].contains("\"method\":\"session/prompt\""),
            "{contents}"
        );
        assert_eq!(contents.matches("\"method\":\"session/new\"").count(), 1);
        assert_eq!(
            contents.matches("\"sessionId\":\"mock-session\"").count(),
            4
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_reasoning_switch_uses_agentastic_option_id() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests.jsonl");
        let script = logging_acp_script_with_thought(&log, "reasoning_effort");
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), script],
        };
        let bot = "acp-agentastic-effort-test";
        let mut ctx = test_ctx(dir.path().into());
        ctx.bot_name = bot.into();
        ctx.model = Some("agentastic:code-free-high".into());
        harness.run_turn(&ctx, "one").await.unwrap();
        reset_bot_sessions(bot).await;

        let contents = std::fs::read_to_string(log).unwrap();
        assert!(
            contents.contains("\"configId\":\"model\"") && contents.contains("\"value\":\"agentastic:code-free\""),
            "{contents}"
        );
        assert!(
            contents.contains("\"configId\":\"reasoning_effort\"") && contents.contains("\"value\":\"high\""),
            "{contents}"
        );
        assert!(!contents.contains("\"configId\":\"thought_level\""), "{contents}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_mcp_servers_are_passed_to_session_new() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests.jsonl");
        let script = logging_acp_script(&log);
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), script],
        };
        let bot = "acp-mcp-pass-through-test";
        let mut ctx = test_ctx(dir.path().into());
        ctx.bot_name = bot.into();
        ctx.mcp_servers = vec![json!({"command": "test-mcp", "args": ["one", "two"]})];
        harness.run_turn(&ctx, "hello").await.unwrap();
        reset_bot_sessions(bot).await;

        let contents = std::fs::read_to_string(log).unwrap();
        let line = contents
            .lines()
            .find(|line| line.contains("\"method\":\"session/new\""))
            .expect("session/new request");
        let request: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            request["params"]["mcpServers"],
            json!([{"command": "test-mcp", "args": ["one", "two"]}])
        );
    }

    #[cfg(unix)]
    fn streaming_acp_script() -> String {
        r##"read -r request
echo '{"jsonrpc":"2.0","id":0,"result":{}}'
read -r request
echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"stream-test"}}'
read -r request
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"draft"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":" more"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","kind":"read"}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"final"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":" answer"}}}}'
echo '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}'
"##
        .into()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_stream_tx_receives_current_segment_and_resets_on_tools() {
        let dir = tempfile::tempdir().unwrap();
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), streaming_acp_script()],
        };
        let bot = "acp-stream-test";
        let mut ctx = test_ctx(dir.path().into());
        ctx.bot_name = bot.into();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.stream_tx = Some(tx);
        let out = harness.run_turn(&ctx, "hello").await.unwrap();
        reset_bot_sessions(bot).await;
        assert_eq!(out.reply, "final answer");
        let mut streamed = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            streamed.push(chunk);
        }
        assert_eq!(
            streamed,
            vec!["draft", "draft more", "", "final", "final answer"]
        );
    }

    #[cfg(unix)]
    fn cancellable_acp_script() -> String {
        r##"read -r request
echo '{"jsonrpc":"2.0","id":0,"result":{}}'
read -r request
echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"cancel-test"}}'
read -r request
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"partial"}}}}'
read -r cancel
echo '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"cancelled"}}'
while IFS= read -r line; do
  :
done
"##
        .into()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_cancel_watch_aborts_turn_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let harness = AcpHarness {
            argv: vec!["sh".into(), "-c".into(), cancellable_acp_script()],
        };
        let bot = "acp-cancel-test";
        let mut ctx = test_ctx(dir.path().into());
        ctx.bot_name = bot.into();
        let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.stream_tx = Some(stream_tx);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        ctx.cancel = Some(cancel_rx);
        let task = tokio::spawn(async move { harness.run_turn(&ctx, "hello").await });
        tokio::time::timeout(Duration::from_secs(2), stream_rx.recv())
            .await
            .expect("mock agent did not start the turn");
        cancel_tx.send(true).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(4), task)
            .await
            .expect("cancelled turn did not conclude")
            .expect("turn task panicked")
            .unwrap_err();
        assert!(
            matches!(&err, Error::Harness(message) if message == "turn cancelled"),
            "{err}"
        );
        reset_bot_sessions(bot).await;
    }
}

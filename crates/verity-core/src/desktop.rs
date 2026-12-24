//! Shared desktop backend: Telegram session, bot roster, harness
//! detection/installation, and the interactive login flow.
//!
//! Both desktop frontends drive this module — the Rune GUI
//! (`verity-gui`) and the WinUI host (`verity-winui-host`) — so the
//! orchestration lives here exactly once. Each frontend maps its own
//! command/event types onto [`DesktopCmd`]/[`DesktopEv`]; the WinUI
//! host uses them directly as its JSON-lines wire protocol.
//!
//! Commands arrive on a Tokio channel; events leave through the `emit`
//! callback. `RunOptions::timers` controls the GUI's periodic view
//! polling and roster refresh — wire-protocol hosts drive refreshes
//! explicitly instead.

use std::time::Duration;

use grammers_session::defs::PeerRef;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use crate::botapi::BotApi;
use crate::config::Config;
use crate::mtproto::{LoginCodeResult, Tg, TgEvent, TopicMessage};
use crate::store::{Bot, Store};
use crate::{Error, Result};

const HISTORY: i32 = 100;

/// CREATE_NO_WINDOW: console programs spawned by a GUI process
/// (installers, `cmd /c start` for links) must not pop a console
/// window next to it.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Hide the console a console-subsystem child would otherwise allocate
/// when its parent is a GUI process. No-op elsewhere.
pub(crate) fn hide_console(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

/// One row of the sidebar.
#[derive(Debug, Clone, Serialize)]
pub struct DmRow {
    pub user_id: i64,
    pub label: String,
    /// The bot's DM peer resolved — false greys the row out.
    pub available: bool,
}

/// One known agent harness and whether it is usable right now.
#[derive(Debug, Clone, Serialize)]
pub struct HarnessInfo {
    pub id: String,
    pub label: String,
    /// Binary or shell command the harness would run.
    pub bin: String,
    pub installed: bool,
    /// True when the backend knows an automated install recipe.
    pub installable: bool,
    pub note: String,
}

/// Commands a desktop frontend can send to the backend. The serde
/// representation is the WinUI wire protocol; keep variants snake_case
/// and additive.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DesktopCmd {
    /// Save Telegram API credentials entered during onboarding.
    Configure {
        api_id: String,
        api_hash: String,
    },
    LoginPhone {
        phone: String,
    },
    /// The literal string `resend` asks Telegram for the next delivery channel.
    LoginCode {
        code: String,
    },
    LoginPassword {
        password: String,
    },
    Refresh,
    Poll,
    Select {
        user_id: i64,
    },
    Send {
        text: String,
    },
    /// Upload and post files into the open chat; the caption rides on the
    /// first file, the rest go bare.
    SendFiles {
        paths: Vec<std::path::PathBuf>,
        caption: String,
    },
    React {
        msg_id: i32,
        emoji: String,
        chosen: bool,
    },
    /// Create a bot through @BotFather and register it in the roster.
    CreateBot {
        name: String,
        username: String,
        instructions: String,
        provider: String,
        model: Option<String>,
        greeting: Option<String>,
    },
    /// Register an existing BotFather token in the roster.
    RegisterBot {
        name: String,
        token: String,
        instructions: String,
        provider: String,
        model: Option<String>,
        greeting: Option<String>,
    },
    /// Override the pi binary path used by the pi harness.
    SetPiBin {
        bin: String,
    },
    /// Re-probe PATH for known agent harnesses and emit `harnesses`.
    DetectHarnesses,
    /// Install a known harness (`pi`, `claude-code-acp`, `codex`).
    InstallHarness {
        id: String,
    },
}

/// Events the backend emits toward a desktop frontend. Like
/// [`DesktopCmd`], the serde representation is the WinUI wire protocol;
/// additive changes are safe, renames are not.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DesktopEv {
    /// Full refresh: DM list, current selection, its messages.
    Snapshot {
        me: Option<i64>,
        dms: Vec<DmRow>,
        selected_user_id: Option<i64>,
        messages: Vec<TopicMessage>,
    },
    /// New messages for one view.
    Messages {
        user_id: i64,
        messages: Vec<TopicMessage>,
    },
    /// One-line status / error for the footer.
    Status {
        message: String,
    },
    NeedApiKeys,
    NeedPhone,
    NeedCode {
        delivery: String,
        next_delivery: Option<String>,
    },
    NeedPassword,
    LoggedIn,
    /// A bot was just created/registered — the frontend can leave its
    /// setup screen. A roster snapshot follows.
    BotReady {
        name: String,
        username: Option<String>,
    },
    /// Bot creation/registration failed; the frontend re-enables its
    /// form. Details are in the preceding status events.
    BotSetupFailed,
    /// Detection results for the known agent harnesses.
    Harnesses {
        items: Vec<HarnessInfo>,
    },
}

/// How the backend's main loop paces itself.
pub struct RunOptions {
    /// Poll the open conversation every 3s and refresh the roster every
    /// 30s (the Rune GUI's behavior). Wire-protocol hosts pass `false`
    /// and drive `Poll`/`Refresh` commands themselves.
    pub timers: bool,
}

pub type Emit = std::sync::Arc<dyn Fn(DesktopEv) + Send + Sync>;

fn status(emit: &Emit, message: impl Into<String>) {
    emit.as_ref()(DesktopEv::Status {
        message: message.into(),
    });
}

/// Is `bin` discoverable on PATH? PATHEXT-aware on Windows.
fn on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.BAT;.CMD".into())
            .split(';')
            .map(|e| e.to_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&paths).any(|dir| {
        let cand = dir.join(bin);
        if cand.is_file() {
            return true;
        }
        exts.iter()
            .any(|ext| !ext.is_empty() && dir.join(format!("{bin}{ext}")).is_file())
    })
}

/// Probe PATH for every harness the setup screen knows about.
fn probe_harnesses() -> Vec<HarnessInfo> {
    let pi_found = on_path("pi");
    let pirs_found = on_path("pirs");
    vec![
        HarnessInfo {
            id: "agentastic".into(),
            label: "agentastic — Agentastic Code Free High over ACP".into(),
            bin: "agentastic".into(),
            installed: on_path("agentastic"),
            installable: false,
            note: "releases.agentastic.ai/agent/install.sh".into(),
        },
        HarnessInfo {
            id: "devin".into(),
            label: "devin — Devin over ACP".into(),
            bin: "devin".into(),
            installed: on_path("devin"),
            installable: true,
            note: "cli.devin.ai installer".into(),
        },
        HarnessInfo {
            id: "pi".into(),
            label: "pi — pi agent CLI".into(),
            bin: if pi_found {
                "pi"
            } else if pirs_found {
                "pirs"
            } else {
                "pi"
            }
            .into(),
            installed: pi_found || pirs_found,
            installable: true,
            note: "cargo install pi-rs".into(),
        },
        HarnessInfo {
            id: "echo".into(),
            label: "echo — test harness".into(),
            bin: String::new(),
            installed: true,
            installable: false,
            note: "built-in".into(),
        },
        HarnessInfo {
            id: "claude-code-acp".into(),
            label: "claude-code-acp — Claude over ACP".into(),
            bin: "claude-code-acp".into(),
            installed: on_path("claude-code-acp"),
            installable: true,
            note: "npm install -g @zed-industries/claude-code-acp".into(),
        },
        HarnessInfo {
            id: "codex".into(),
            label: "codex acp — Codex over ACP".into(),
            bin: "codex".into(),
            installed: on_path("codex"),
            installable: true,
            note: "npm install -g @openai/codex".into(),
        },
    ]
}

fn emit_harnesses(emit: &Emit) {
    emit.as_ref()(DesktopEv::Harnesses {
        items: probe_harnesses(),
    });
}

/// Run the install recipe for a known harness, streaming output lines as
/// status events. Always re-probes and re-emits `harnesses` when done.
async fn install_harness(id: &str, emit: &Emit) {
    let (prog, args): (&str, Vec<&str>) = match id {
        "pi" => ("cargo", vec!["install", "pi-rs"]),
        "claude-code-acp" => (
            "npm",
            vec!["install", "-g", "@zed-industries/claude-code-acp"],
        ),
        "devin" if cfg!(windows) => (
            "powershell",
            vec!["-c", "irm https://cli.devin.ai/install.ps1 | iex"],
        ),
        "devin" => (
            "sh",
            vec!["-c", "curl -fsSL https://cli.devin.ai/install.sh | sh"],
        ),
        "codex" => ("npm", vec!["install", "-g", "@openai/codex"]),
        other => {
            status(emit, format!("no install recipe for '{other}'"));
            emit_harnesses(emit);
            return;
        }
    };
    if !on_path(prog) {
        status(
            emit,
            format!("can't install {id}: '{prog}' itself is not on PATH"),
        );
        emit_harnesses(emit);
        return;
    }
    status(
        emit,
        format!("installing {id} — this can take a few minutes…"),
    );

    // npm is a batch script on Windows: route it through cmd.exe there.
    let mut cmd = if cfg!(windows) && prog == "npm" {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/c").arg(prog).args(&args);
        c
    } else {
        let mut c = tokio::process::Command::new(prog);
        c.args(&args);
        c
    };
    hide_console(&mut cmd);
    let mut child = match cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            status(emit, format!("install {id}: {e}"));
            emit_harnesses(emit);
            return;
        }
    };

    fn forward<S>(stream: S, emit: Emit) -> tokio::task::JoinHandle<()>
    where
        S: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if !t.is_empty() {
                    status(&emit, t.to_string());
                }
            }
        })
    }
    let mut tasks = Vec::new();
    if let Some(out) = child.stdout.take() {
        tasks.push(forward(out, emit.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tasks.push(forward(err, emit.clone()));
    }
    let result = child.wait().await;
    for task in tasks {
        let _ = task.await;
    }

    match result {
        Ok(exit) if exit.success() => {
            status(emit, format!("{id} installed"));
            // `cargo install pi-rs` provides `pirs`, not `pi` — point the
            // harness at it when upstream pi itself is absent.
            if id == "pi" && !on_path("pi") && on_path("pirs") {
                if let Ok(mut cfg) = Config::load() {
                    cfg.pi_bin = Some("pirs".into());
                    if let Err(e) = cfg.save() {
                        status(emit, format!("save pi_bin: {e}"));
                    }
                }
            }
        }
        Ok(exit) => status(emit, format!("install {id} failed ({exit})")),
        Err(e) => status(emit, format!("install {id}: {e}")),
    }
    emit_harnesses(emit);
}

/// Registered bots from the local roster. This is a synchronous sqlite
/// read, so keep it before any await and never hold the store across one.
fn roster() -> Vec<Bot> {
    Config::db_path()
        .and_then(|p| Store::open(&p))
        .and_then(|s| s.list_bots())
        .unwrap_or_default()
}

/// A registered bot's DM target: display label plus the resolved peer of
/// your 1:1 chat, when Telegram already has one.
struct Dm {
    user_id: i64,
    label: String,
    peer: Option<PeerRef>,
}

/// Build the sidebar: one row per registered bot. Bots whose tokens or
/// chats are unavailable stay visible but greyed out. Missing DM chats are
/// bootstrapped with `/start`; Telegram bots cannot write first.
async fn build_dms(tg: &Tg) -> Vec<Dm> {
    let mut out = Vec::new();
    for b in roster() {
        let mut username = b.username.clone();
        let user_id = match BotApi::new(&b.token).get_me().await {
            Ok(me) => {
                username = username.or(me.username);
                Some(me.id)
            }
            Err(_) => None,
        };
        let label = match &username {
            Some(u) => format!("@{u}"),
            None => b.name.clone(),
        };
        let dm = match user_id {
            Some(id) => {
                let mut peer = tg.peer_for_user(id).await.ok();
                if peer.is_none() {
                    if let Some(uname) = &username {
                        if let Ok(Some(p)) = tg.resolve_username_peer(uname).await {
                            if tg.send_message(p, "/start").await.is_ok() {
                                peer = Some(p);
                            }
                        }
                    }
                }
                Dm {
                    user_id: id,
                    label,
                    peer,
                }
            }
            None => Dm {
                user_id: -(out.len() as i64) - 1,
                label,
                peer: None,
            },
        };
        out.push(dm);
    }
    out
}

/// Network calls in grammers wait forever when Telegram is unreachable —
/// the sender pool retries internally and never surfaces an error. Cap
/// every RPC so the frontend can say what is wrong instead of hanging.
async fn rpc<T>(what: &str, fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    rpc_within(what, Duration::from_secs(20), fut).await
}

async fn rpc_within<T>(
    what: &str,
    dur: Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(dur, fut).await {
        Ok(r) => r,
        Err(_) => Err(Error::Mtproto(format!(
            "{what}: Telegram did not answer within {}s",
            dur.as_secs()
        ))),
    }
}

/// Shared tail of bot creation/registration: verify the token, insert
/// into the roster, roll a profile picture, bootstrap the DM, emit events.
#[allow(clippy::too_many_arguments)]
async fn adopt_bot(
    tg: &Tg,
    emit: &Emit,
    name: String,
    token: String,
    instructions: String,
    provider: String,
    model: Option<String>,
    greeting: Option<String>,
) -> bool {
    let me = match rpc("getMe", BotApi::new(&token).get_me()).await {
        Ok(m) => m,
        Err(e) => {
            status(emit, format!("getMe: {e}"));
            emit.as_ref()(DesktopEv::BotSetupFailed);
            return false;
        }
    };
    let bot = Bot {
        name,
        token,
        username: me.username,
        instructions,
        provider,
        model,
        greeting,
    };
    let added = Config::db_path()
        .and_then(|p| Store::open(&p))
        .and_then(|s| s.add_bot(&bot));
    if let Err(e) = added {
        status(emit, format!("register: {e}"));
        emit.as_ref()(DesktopEv::BotSetupFailed);
        return false;
    }
    status(emit, format!("registered {}", bot.name));

    // Profile picture is a nice-to-have; never block setup on it.
    if let Ok(png) =
        crate::pfp::render_opts(crate::pfp::name_seed(&bot.name), 512, None)
    {
        if let Err(e) = rpc("set pfp", BotApi::new(&bot.token).set_profile_photo(png)).await {
            status(emit, format!("pfp skipped: {e}"));
        }
    }

    // Bootstrap the 1:1 DM. A failure here only means the user must press
    // start themselves, so report it but still count registration as ready.
    if let Some(uname) = bot.username.clone() {
        match rpc("resolve bot", tg.resolve_username_peer(&uname)).await {
            Ok(Some(peer)) => {
                if let Err(e) = rpc("send start", tg.send_message(peer, "/start")).await {
                    status(
                        &emit,
                        format!("dm bootstrap: {e} — send /start to @{uname} manually"),
                    );
                }
            }
            Ok(None) => status(
                emit,
                format!("@{uname} not resolvable yet — send /start manually"),
            ),
            Err(e) => status(emit, format!("dm bootstrap: {e}")),
        }
    }
    emit.as_ref()(DesktopEv::BotReady {
        name: bot.name.clone(),
        username: bot.username.clone(),
    });
    true
}

/// Messages for one DM; retries peer resolution so a chat created after
/// startup appears on the next refresh.
async fn fetch_view(tg: &Tg, dms: &mut [Dm], user_id: i64) -> Result<Vec<TopicMessage>> {
    let dm = dms
        .iter_mut()
        .find(|d| d.user_id == user_id)
        .ok_or_else(|| Error::Mtproto("bot is gone".into()))?;
    if dm.peer.is_none() && user_id > 0 {
        dm.peer = rpc("resolve peer", tg.peer_for_user(user_id)).await.ok();
    }
    match dm.peer {
        Some(p) => rpc("history", tg.dm_history(p, HISTORY)).await,
        None => Err(Error::Mtproto(format!("no 1:1 chat with {} yet", dm.label))),
    }
}

/// Re-list DMs and re-fetch the selected conversation.
async fn refresh_all(tg: &Tg, dms: &mut Vec<Dm>, selected: &mut Option<i64>, emit: &Emit) {
    let me = tg.self_id().await.ok();
    *dms = build_dms(tg).await;
    let still_there = selected.is_some_and(|id| dms.iter().any(|d| d.user_id == id));
    if !still_there {
        *selected = dms.first().map(|d| d.user_id);
    }
    let messages = match *selected {
        Some(id) => fetch_view(tg, dms, id).await.unwrap_or_default(),
        None => vec![],
    };
    emit.as_ref()(DesktopEv::Snapshot {
        me,
        dms: dms
            .iter()
            .map(|d| DmRow {
                user_id: d.user_id,
                label: d.label.clone(),
                available: d.peer.is_some(),
            })
            .collect(),
        selected_user_id: *selected,
        messages,
    });
}

/// Load API credentials, asking through the frontend and saving
/// `config.toml` when they are missing. Environment credentials still win.
async fn ensure_api_credentials(
    rx: &mut mpsc::UnboundedReceiver<DesktopCmd>,
    emit: &Emit,
) -> Option<(i32, String)> {
    let mut cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            status(emit, format!("config: {e}"));
            return None;
        }
    };
    loop {
        if let Ok(creds) = cfg.api_credentials() {
            return Some(creds);
        }
        emit.as_ref()(DesktopEv::NeedApiKeys);
        status(emit, "Telegram API credentials needed");
        loop {
            let cmd = rx.recv().await?;
            if let DesktopCmd::Configure { api_id, api_hash } = cmd {
                let api_id = match api_id.trim().parse::<i32>() {
                    Ok(v) if v > 0 => v,
                    _ => {
                        status(emit, "api_id must be a positive number");
                        continue;
                    }
                };
                let api_hash = api_hash.trim().to_string();
                if api_hash.is_empty() {
                    status(emit, "api_hash cannot be empty");
                    continue;
                }
                cfg.api_id = Some(api_id);
                cfg.api_hash = Some(api_hash);
                match cfg.save() {
                    Ok(()) => {
                        status(emit, "API credentials saved");
                        break;
                    }
                    Err(e) => status(emit, format!("save config: {e}")),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginOutcome {
    Done,
    Aborted,
    InvalidCredentials,
}

fn is_api_credential_error(e: &Error) -> bool {
    let text = e.to_string().to_ascii_lowercase();
    text.contains("api_id_invalid") || text.contains("api_hash_invalid")
}

/// Remove only credentials stored in `config.toml`; environment-provided
/// credentials cannot be rewritten and therefore stop the retry loop.
fn clear_configured_api_credentials() -> bool {
    let Ok(mut cfg) = Config::load() else {
        return false;
    };
    let had_configured = cfg.api_id.is_some() || cfg.api_hash.is_some();
    cfg.api_id = None;
    cfg.api_hash = None;
    had_configured && cfg.save().is_ok()
}

/// Interactive Telegram login driven by commands from the frontend.
async fn telegram_login(
    tg: &Tg,
    rx: &mut mpsc::UnboundedReceiver<DesktopCmd>,
    emit: &Emit,
) -> LoginOutcome {
    'phone: loop {
        emit.as_ref()(DesktopEv::NeedPhone);
        let phone = loop {
            match rx.recv().await {
                Some(DesktopCmd::LoginPhone { phone }) if !phone.trim().is_empty() => {
                    break phone.trim().to_string()
                }
                Some(_) => {}
                None => return LoginOutcome::Aborted,
            }
        };

        status(emit, "sending login code…");
        let mut challenge = match rpc("send code", tg.login_send_code(&phone)).await {
            Ok(c) => c,
            Err(e) if is_api_credential_error(&e) => {
                status(emit, format!("Telegram rejected the API credentials: {e}"));
                return LoginOutcome::InvalidCredentials;
            }
            Err(e) => {
                status(emit, format!("send code: {e}"));
                continue 'phone;
            }
        };

        'code: loop {
            emit.as_ref()(DesktopEv::NeedCode {
                delivery: challenge.delivery.clone(),
                next_delivery: challenge.next_delivery.clone(),
            });
            let input = loop {
                match rx.recv().await {
                    Some(DesktopCmd::LoginCode { code }) if !code.trim().is_empty() => {
                        break code.trim().to_string()
                    }
                    Some(DesktopCmd::LoginPhone { .. }) => continue 'phone,
                    Some(_) => {}
                    None => return LoginOutcome::Aborted,
                }
            };

            if input.eq_ignore_ascii_case("resend") {
                status(emit, "resending login code…");
                match rpc("resend code", tg.login_resend_code(&phone, &challenge)).await {
                    Ok(c) => {
                        challenge = c;
                        status(emit, "code resent");
                    }
                    Err(e) => status(emit, format!("resend: {e}")),
                }
                continue 'code;
            }

            status(emit, "checking login code…");
            match rpc(
                "check code",
                tg.login_submit_code(&phone, &challenge, &input),
            )
            .await
            {
                Ok(LoginCodeResult::Done) => {
                    emit.as_ref()(DesktopEv::LoggedIn);
                    return LoginOutcome::Done;
                }
                Ok(LoginCodeResult::PasswordNeeded) => loop {
                    emit.as_ref()(DesktopEv::NeedPassword);
                    let password = loop {
                        match rx.recv().await {
                            Some(DesktopCmd::LoginPassword { password })
                                if !password.is_empty() =>
                            {
                                break password
                            }
                            Some(_) => {}
                            None => return LoginOutcome::Aborted,
                        }
                    };
                    status(emit, "checking 2FA password…");
                    match rpc("check password", tg.login_submit_password(&password)).await {
                        Ok(()) => {
                            emit.as_ref()(DesktopEv::LoggedIn);
                            return LoginOutcome::Done;
                        }
                        Err(e) => status(emit, format!("2FA: {e}")),
                    }
                },
                Err(e) => {
                    status(emit, format!("{e}"));
                    continue 'code;
                }
            }
        }
    }
}

async fn handle_cmd(
    cmd: DesktopCmd,
    tg: &Tg,
    dms: &mut Vec<Dm>,
    selected: &mut Option<i64>,
    emit: &Emit,
) {
    match cmd {
        DesktopCmd::Refresh => refresh_all(tg, dms, selected, emit).await,
        DesktopCmd::Poll => {
            if let Some(id) = *selected {
                match fetch_view(tg, dms, id).await {
                    Ok(messages) => emit.as_ref()(DesktopEv::Messages { user_id: id, messages }),
                    Err(e) => status(emit, format!("poll: {e}")),
                }
            }
        }
        DesktopCmd::Select { user_id } => {
            *selected = Some(user_id);
            match fetch_view(tg, dms, user_id).await {
                Ok(messages) => emit.as_ref()(DesktopEv::Messages {
                    user_id,
                    messages,
                }),
                Err(e) => status(emit, format!("history: {e}")),
            }
        }
        DesktopCmd::Send { text } => {
            let Some(id) = *selected else {
                status(emit, "nothing selected");
                return;
            };
            let sent = match dms.iter().find(|d| d.user_id == id).and_then(|d| d.peer) {
                Some(p) => rpc("send", tg.send_message(p, &text)).await,
                None => Err(Error::Mtproto("no 1:1 chat to send into".into())),
            };
            if let Err(e) = sent {
                status(emit, format!("send: {e}"));
                return;
            }
            match fetch_view(tg, dms, id).await {
                Ok(messages) => emit.as_ref()(DesktopEv::Messages {
                    user_id: id,
                    messages,
                }),
                Err(e) => status(emit, format!("history: {e}")),
            }
        }
        DesktopCmd::SendFiles { paths, caption } => {
            let Some(id) = *selected else {
                status(emit, "nothing selected");
                return;
            };
            let peer = dms.iter().find(|d| d.user_id == id).and_then(|d| d.peer);
            let Some(peer) = peer else {
                status(emit, "no 1:1 chat to send into");
                return;
            };
            let total = paths.len();
            let mut failed = false;
            for (i, path) in paths.iter().enumerate() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".into());
                status(emit, format!("uploading {name} ({} of {total})…", i + 1));
                // Big files on slow links need a wide budget; the upload
                // is several sequential part RPCs.
                let caption = if i == 0 { caption.as_str() } else { "" };
                let sent = rpc_within(
                    "upload",
                    Duration::from_secs(600),
                    tg.send_file(peer, path, caption),
                )
                .await;
                if let Err(e) = sent {
                    status(emit, format!("upload {name}: {e}"));
                    failed = true;
                    break;
                }
            }
            if !failed {
                status(emit, "");
            }
            match fetch_view(tg, dms, id).await {
                Ok(messages) => emit.as_ref()(DesktopEv::Messages {
                    user_id: id,
                    messages,
                }),
                Err(e) => status(emit, format!("history: {e}")),
            }
        }
        DesktopCmd::React {
            msg_id,
            emoji,
            chosen,
        } => {
            let Some(id) = *selected else {
                status(emit, "nothing selected");
                return;
            };
            let target = dms.iter().find(|d| d.user_id == id).and_then(|d| d.peer);
            match target {
                Some(p) => {
                    let r = rpc(
                        "reaction",
                        tg.send_reaction(p, msg_id, if chosen { None } else { Some(&emoji) }),
                    )
                    .await;
                    if let Err(e) = r {
                        status(emit, format!("reaction: {e}"));
                        return;
                    }
                    match fetch_view(tg, dms, id).await {
                        Ok(messages) => emit.as_ref()(DesktopEv::Messages {
                            user_id: id,
                            messages,
                        }),
                        Err(e) => status(emit, format!("history: {e}")),
                    }
                }
                None => status(emit, "no 1:1 chat to react in"),
            }
        }
        DesktopCmd::CreateBot {
            name,
            username,
            instructions,
            provider,
            model,
            greeting,
        } => {
            status(emit, "asking @BotFather — this takes up to a minute…");
            // The BotFather conversation is several sequential RPCs with
            // reply waits; budget accordingly.
            let created = rpc_within(
                "create bot",
                Duration::from_secs(120),
                tg.create_bot(&name, &username),
            )
            .await;
            match created {
                Err(e) => {
                    status(emit, format!("create bot: {e}"));
                    emit.as_ref()(DesktopEv::BotSetupFailed);
                }
                Ok(token) => {
                    if adopt_bot(
                        tg,
                        emit,
                        name,
                        token,
                        instructions,
                        provider,
                        model,
                        greeting,
                    )
                    .await
                    {
                        refresh_all(tg, dms, selected, emit).await;
                    }
                }
            }
        }
        DesktopCmd::RegisterBot {
            name,
            token,
            instructions,
            provider,
            model,
            greeting,
        } => {
            if adopt_bot(
                tg,
                emit,
                name,
                token,
                instructions,
                provider,
                model,
                greeting,
            )
            .await
            {
                refresh_all(tg, dms, selected, emit).await;
            }
        }
        DesktopCmd::SetPiBin { bin } => match Config::load() {
            Ok(mut cfg) => {
                cfg.pi_bin = Some(bin);
                match cfg.save() {
                    Ok(()) => status(emit, "pi binary saved"),
                    Err(e) => status(emit, format!("save config: {e}")),
                }
            }
            Err(e) => status(emit, format!("config: {e}")),
        },
        DesktopCmd::DetectHarnesses => emit_harnesses(emit),
        DesktopCmd::InstallHarness { id } => install_harness(&id, emit).await,
        DesktopCmd::Configure { .. }
        | DesktopCmd::LoginPhone { .. }
        | DesktopCmd::LoginCode { .. }
        | DesktopCmd::LoginPassword { .. } => status(emit, "already logged in"),
    }
}

/// Drain live Telegram updates and refetch when one lands in the open view.
async fn drain_updates(tg: &Tg, dms: &mut [Dm], selected: Option<i64>, emit: &Emit) {
    match tg.updates().await {
        Ok(events) => {
            let hit = events.iter().any(|ev| match ev {
                TgEvent::Message { chat_hint, .. } => selected == Some(*chat_hint),
                TgEvent::Typing { .. } | TgEvent::Other => false,
            });
            if hit {
                if let Some(id) = selected {
                    match fetch_view(tg, dms, id).await {
                        Ok(messages) => emit.as_ref()(DesktopEv::Messages {
                            user_id: id,
                            messages,
                        }),
                        Err(e) => status(emit, format!("history: {e}")),
                    }
                }
            }
        }
        Err(e) => status(emit, format!("updates: {e}")),
    }
}

/// Connect, log in if needed, then serve commands until the channel
/// closes. `emit` is invoked from this task for every event.
pub async fn run(
    mut rx: mpsc::UnboundedReceiver<DesktopCmd>,
    emit: Emit,
    opts: RunOptions,
) {
    let path = match Config::session_path() {
        Ok(p) => p,
        Err(_) => return status(&emit, "no home dir"),
    };
    if let Ok(home) = Config::home() {
        let _ = std::fs::create_dir_all(home);
    }

    let tg = 'connect: loop {
        status(&emit, "connecting…");
        let Some((api_id, api_hash)) = ensure_api_credentials(&mut rx, &emit).await else {
            return;
        };
        let tg = match Tg::connect(api_id, api_hash, &path).await {
            Ok(t) => t,
            Err(e) => return status(&emit, format!("connect: {e}")),
        };
        // The first RPC is what actually performs the MTProto handshake.
        // grammers retries internally forever, so keep retrying here with
        // a visible status rather than hanging silently.
        let authorized = loop {
            match rpc("auth check", tg.is_authorized()).await {
                Ok(v) => break v,
                Err(e) => {
                    // A wrong system clock makes Telegram reject every
                    // message as "msg_id too high" and looks exactly like
                    // this; say so instead of looping mysteriously.
                    status(
                        &emit,
                        format!("{e} — retrying (if this persists, check that your system clock is correct)"),
                    );
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        };
        match authorized {
            true => break 'connect tg,
            false => match telegram_login(&tg, &mut rx, &emit).await {
                LoginOutcome::Done => {
                    match Config::session_path() {
                        Ok(path) => {
                            if let Err(e) = tg.save_session(&path) {
                                status(&emit, format!("save session: {e}"));
                            }
                        }
                        Err(e) => status(&emit, format!("save session: {e}")),
                    }
                    break 'connect tg;
                }
                LoginOutcome::InvalidCredentials => {
                    if clear_configured_api_credentials() {
                        status(&emit, "re-enter Telegram API credentials");
                        continue 'connect;
                    }
                    return status(
                        &emit,
                        "Telegram rejected the environment-provided API credentials",
                    );
                }
                LoginOutcome::Aborted => return,
            },
        }
    };
    emit.as_ref()(DesktopEv::LoggedIn);
    status(&emit, "");

    let mut dms: Vec<Dm> = Vec::new();
    let mut selected: Option<i64> = None;
    refresh_all(&tg, &mut dms, &mut selected, &emit).await;
    emit_harnesses(&emit);

    // Frontends that don't drive their own refresh timers get the GUI's
    // pacing: poll the open conversation every 3s, the roster every 30s.
    // The UI never needs a busy timer: the backend itself polls reactions
    // for the open DM and refreshes the roster snapshot periodically.
    let mut poll = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(3),
        Duration::from_secs(3),
    );
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut refresh = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(30),
    );
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { return };
                handle_cmd(cmd, &tg, &mut dms, &mut selected, &emit).await;
            }
            _ = poll.tick(), if opts.timers && selected.is_some() => {
                handle_cmd(DesktopCmd::Poll, &tg, &mut dms, &mut selected, &emit).await;
            }
            _ = refresh.tick(), if opts.timers => {
                handle_cmd(DesktopCmd::Refresh, &tg, &mut dms, &mut selected, &emit).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(120)) => {
                drain_updates(&tg, &mut dms, selected, &emit).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_harnesses_covers_known_harnesses() {
        let items = probe_harnesses();
        for id in ["agentastic", "devin", "pi", "echo", "claude-code-acp", "codex"] {
            assert!(
                items.iter().any(|h| h.id == id),
                "missing harness entry {id}"
            );
        }
        let echo = items.iter().find(|h| h.id == "echo").unwrap();
        assert!(echo.installed);
        assert!(!echo.installable);
    }
}

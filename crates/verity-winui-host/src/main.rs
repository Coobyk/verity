//! JSON-lines host for the WinUI 3 desktop shell.
//!
//! The WinUI process owns presentation only. This binary owns Telegram,
//! the local Verity configuration, and the bot roster — all through
//! [`verity_core::desktop`], the backend shared with the Rune GUI.
//! Commands arrive on stdin as one JSON object per line; events leave on
//! stdout the same way. Keep every diagnostic off stdout — it is part of
//! the wire protocol.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use verity_core::desktop::{self, DesktopCmd, DesktopEv, DmRow, HarnessInfo, RunOptions};
use verity_core::mtproto::{split_math, Blk, TopicMessage};

/// Commands the WinUI shell can send — the shared backend's wire types.
type Cmd = DesktopCmd;

/// A rendered formula in the local cache. Sending paths instead of image
/// bytes keeps the JSON protocol small; the shell and host always run on
/// the same machine.
#[derive(Debug, Clone, Serialize)]
struct MathImage {
    path: String,
    display: bool,
}

/// `TopicMessage` plus host-rendered math attachments. Flattening keeps
/// the existing message fields stable while adding `math` additively.
#[derive(Debug, Serialize)]
struct WireMessage {
    #[serde(flatten)]
    message: TopicMessage,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    math: Vec<MathImage>,
}

/// Events emitted to the WinUI shell. The serde representation is the
/// wire protocol; additive changes are safe, renames are not.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Ev {
    Snapshot {
        me: Option<i64>,
        dms: Vec<DmRow>,
        selected_user_id: Option<i64>,
        messages: Vec<WireMessage>,
    },
    Messages {
        user_id: i64,
        messages: Vec<WireMessage>,
    },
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
    /// A bot was just created/registered — the shell can leave its
    /// setup screen. A roster snapshot follows.
    BotReady {
        name: String,
        username: Option<String>,
    },
    /// Bot creation/registration failed; the shell re-enables its form.
    /// Details are in the preceding status events.
    BotSetupFailed,
    /// Detection results for the known agent harnesses.
    Harnesses {
        items: Vec<HarnessInfo>,
    },
}

impl From<DesktopEv> for Ev {
    fn from(ev: DesktopEv) -> Self {
        match ev {
            DesktopEv::Snapshot {
                me,
                dms,
                selected_user_id,
                messages,
            } => Ev::Snapshot {
                me,
                dms,
                selected_user_id,
                messages: wire_messages(messages),
            },
            DesktopEv::Messages { user_id, messages } => Ev::Messages {
                user_id,
                messages: wire_messages(messages),
            },
            DesktopEv::Status { message } => Ev::Status { message },
            DesktopEv::NeedApiKeys => Ev::NeedApiKeys,
            DesktopEv::NeedPhone => Ev::NeedPhone,
            DesktopEv::NeedCode {
                delivery,
                next_delivery,
            } => Ev::NeedCode {
                delivery,
                next_delivery,
            },
            DesktopEv::NeedPassword => Ev::NeedPassword,
            DesktopEv::LoggedIn => Ev::LoggedIn,
            DesktopEv::BotReady { name, username } => Ev::BotReady { name, username },
            DesktopEv::BotSetupFailed => Ev::BotSetupFailed,
            DesktopEv::Harnesses { items } => Ev::Harnesses { items },
        }
    }
}

type MathRenderCache = Mutex<HashMap<(String, bool), Option<PathBuf>>>;

fn math_render_cache() -> &'static MathRenderCache {
    static CACHE: OnceLock<MathRenderCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Render one formula into `~/verity/math-cache`. Compile failures are
/// cached as `None` too, so one malformed formula does not cost a Typst
/// compile on every refresh.
fn render_math_image(tex: &str, display: bool) -> Option<PathBuf> {
    let key = (tex.to_string(), display);
    if let Ok(cache) = math_render_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
    }

    let rendered = (|| {
        let png = verity_math::render_latex(tex, display, 1.0, true).ok()?;
        let digest = Sha256::digest(format!("{display}\0{tex}"));
        let dir = verity_core::config::Config::home().ok()?.join("math-cache");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{digest:x}.png"));
        if !path.exists() {
            std::fs::write(&path, png).ok()?;
        }
        Some(path)
    })();

    if let Ok(mut cache) = math_render_cache().lock() {
        cache.insert(key, rendered.clone());
    }
    rendered
}

/// Convert Telegram messages into the shell's wire form, rendering any
/// LaTeX blocks the core splitter finds.
fn wire_messages(messages: Vec<TopicMessage>) -> Vec<WireMessage> {
    messages
        .into_iter()
        .map(|mut message| {
            let mut display_text = String::new();
            let mut display_spans = Vec::new();
            let mut math = Vec::new();
            for block in split_math(&message) {
                match block {
                    Blk::Text { text, spans } => {
                        let base = display_text.len();
                        display_text.push_str(&text);
                        display_spans.extend(spans.into_iter().map(|(_, mut span)| {
                            span.start += base;
                            span
                        }));
                    }
                    Blk::Math { tex, display } => {
                        if let Some(path) = render_math_image(&tex, display) {
                            math.push(MathImage {
                                path: path.to_string_lossy().into_owned(),
                                display,
                            });
                        } else {
                            // Rendering failure should not silently delete the
                            // formula; fall back to its source text.
                            display_text.push_str(&tex);
                        }
                    }
                }
            }
            // The shell displays math as images, so the raw TeX delimiters
            // must not appear a second time in the text run.
            message.text = display_text;
            message.spans = display_spans;
            WireMessage { message, math }
        })
        .collect()
}

fn status(tx: &mpsc::UnboundedSender<Ev>, message: impl Into<String>) {
    let _ = tx.send(Ev::Status {
        message: message.into(),
    });
}

#[tokio::main]
async fn main() {
    // Diagnostics must stay on stderr; stdout is the wire protocol.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .init();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Ev>();

    // stdin reader: malformed input is reported as a protocol event rather
    // than written directly, because stdout is reserved for JSON.
    let stdin_events = ev_tx.clone();
    tokio::spawn(async move {
        let stdin = BufReader::new(tokio::io::stdin());
        let mut lines = stdin.lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) if !line.trim().is_empty() => {
                    // Tolerate a stray UTF-8 BOM from Windows-side writers.
                    let line = line.trim_start_matches('\u{feff}');
                    match serde_json::from_str::<Cmd>(line) {
                        Ok(cmd) => {
                            if cmd_tx.send(cmd).is_err() {
                                break;
                            }
                        }
                        Err(e) => status(&stdin_events, format!("bad command json: {e}")),
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => break,
            }
        }
    });

    // Single stdout writer, so events can never interleave mid-line.
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(ev) = ev_rx.recv().await {
            let mut line = match serde_json::to_vec(&ev) {
                Ok(v) => v,
                Err(_) => continue,
            };
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    // Shared backend events -> wire events (with math rendering).
    let wire_tx = ev_tx;
    let d_emit: desktop::Emit = std::sync::Arc::new(move |ev| {
        let _ = wire_tx.send(Ev::from(ev));
    });
    desktop::run(cmd_rx, d_emit, RunOptions { timers: false }).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_wire_names_are_stable() {
        let cmd: Cmd = serde_json::from_str(r#"{"type":"login_code","code":"12345"}"#).unwrap();
        assert!(matches!(cmd, Cmd::LoginCode { .. }));
        let cmd: Cmd =
            serde_json::from_str(r#"{"type":"react","msg_id":7,"emoji":"👍","chosen":true}"#)
                .unwrap();
        assert!(matches!(cmd, Cmd::React { msg_id: 7, .. }));
    }

    #[test]
    fn wire_message_flattens_topic_fields() {
        let wire = wire_messages(vec![TopicMessage {
            id: 1,
            date: 0,
            sender: "test".into(),
            sender_id: Some(1),
            text: "plain text".into(),
            spans: vec![],
            reactions: vec![],
        }]);
        let json = serde_json::to_value(&wire[0]).unwrap();
        assert_eq!(json["text"], "plain text");
        assert_eq!(json["sender"], "test");
        assert!(json.get("math").is_none());
    }

    #[test]
    fn event_wire_names_are_stable() {
        let json = serde_json::to_value(Ev::NeedCode {
            delivery: "telegram".into(),
            next_delivery: None,
        })
        .unwrap();
        assert_eq!(json["type"], "need_code");
        assert!(json.get("next_delivery").is_some());
    }
}

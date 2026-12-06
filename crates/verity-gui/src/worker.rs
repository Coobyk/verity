//! Telegram/config worker for the Rune UI.
//!
//! The UI thread owns presentation only. All backend orchestration —
//! MTProto session, bot roster, harness detection and installation,
//! interactive login — lives in [`verity_core::desktop`], shared with
//! the WinUI host. This module keeps the GUI's command/event types and
//! maps them onto the shared backend's.

use std::sync::Arc;

use tokio::sync::mpsc;
use verity_core::desktop::{self, DesktopCmd, DesktopEv, RunOptions};
use verity_core::mtproto::TopicMessage;
pub use verity_core::desktop::{DmRow, HarnessInfo};

/// What the transcript pane is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sel {
    /// Your 1:1 chat with a registered bot, by bot user id.
    Dm(i64),
}

/// Which onboarding field currently owns the composer-style input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginStep {
    ApiId,
    ApiHash,
    Phone,
    Code {
        delivery: String,
        resend: Option<String>,
    },
    Password,
    Busy,
}

/// Commands the Rune UI can send to the worker.
#[derive(Debug)]
pub enum Cmd {
    Configure {
        api_id: String,
        api_hash: String,
    },
    LoginPhone(String),
    /// The literal string `resend` asks Telegram for the next delivery channel.
    LoginCode(String),
    LoginPassword(String),
    Refresh,
    Select(Sel),
    Send(String),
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
    CreateBot {
        name: String,
        username: String,
        instructions: String,
        provider: String,
        model: Option<String>,
        greeting: Option<String>,
    },
    RegisterBot {
        name: String,
        token: String,
        instructions: String,
        provider: String,
        model: Option<String>,
        greeting: Option<String>,
    },
    SetPiBin(String),
    DetectHarnesses,
    InstallHarness(String),
}

/// Events the worker emits toward the Rune UI.
#[derive(Debug)]
pub enum Ev {
    /// Full refresh: DM list, current selection, its messages.
    Snapshot {
        dms: Vec<DmRow>,
        selected: Option<Sel>,
        messages: Vec<TopicMessage>,
        /// Your own user id — messages carrying it render as "mine".
        me: Option<i64>,
    },
    /// New messages for one view (ignored if not selected anymore).
    Messages {
        sel: Sel,
        messages: Vec<TopicMessage>,
    },
    /// One-line status / error for the footer.
    Status(String),
    NeedApiKeys,
    NeedPhone,
    NeedCode {
        delivery: String,
        resend: Option<String>,
    },
    NeedPassword,
    LoggedIn,
    BotReady {
        name: String,
        username: Option<String>,
    },
    BotSetupFailed,
    Harnesses(Vec<HarnessInfo>),
}

fn to_desktop(cmd: Cmd) -> DesktopCmd {
    match cmd {
        Cmd::Configure { api_id, api_hash } => DesktopCmd::Configure { api_id, api_hash },
        Cmd::LoginPhone(phone) => DesktopCmd::LoginPhone { phone },
        Cmd::LoginCode(code) => DesktopCmd::LoginCode { code },
        Cmd::LoginPassword(password) => DesktopCmd::LoginPassword { password },
        Cmd::Refresh => DesktopCmd::Refresh,
        Cmd::Select(Sel::Dm(user_id)) => DesktopCmd::Select { user_id },
        Cmd::Send(text) => DesktopCmd::Send { text },
        Cmd::SendFiles { paths, caption } => DesktopCmd::SendFiles { paths, caption },
        Cmd::React {
            msg_id,
            emoji,
            chosen,
        } => DesktopCmd::React {
            msg_id,
            emoji,
            chosen,
        },
        Cmd::CreateBot {
            name,
            username,
            instructions,
            provider,
            model,
            greeting,
        } => DesktopCmd::CreateBot {
            name,
            username,
            instructions,
            provider,
            model,
            greeting,
        },
        Cmd::RegisterBot {
            name,
            token,
            instructions,
            provider,
            model,
            greeting,
        } => DesktopCmd::RegisterBot {
            name,
            token,
            instructions,
            provider,
            model,
            greeting,
        },
        Cmd::SetPiBin(bin) => DesktopCmd::SetPiBin { bin },
        Cmd::DetectHarnesses => DesktopCmd::DetectHarnesses,
        Cmd::InstallHarness(id) => DesktopCmd::InstallHarness { id },
    }
}

fn from_desktop(ev: DesktopEv) -> Ev {
    match ev {
        DesktopEv::Snapshot {
            me,
            dms,
            selected_user_id,
            messages,
        } => Ev::Snapshot {
            dms,
            selected: selected_user_id.map(Sel::Dm),
            messages,
            me,
        },
        DesktopEv::Messages { user_id, messages } => Ev::Messages {
            sel: Sel::Dm(user_id),
            messages,
        },
        DesktopEv::Status { message } => Ev::Status(message),
        DesktopEv::NeedApiKeys => Ev::NeedApiKeys,
        DesktopEv::NeedPhone => Ev::NeedPhone,
        DesktopEv::NeedCode {
            delivery,
            next_delivery,
        } => Ev::NeedCode {
            delivery,
            resend: next_delivery,
        },
        DesktopEv::NeedPassword => Ev::NeedPassword,
        DesktopEv::LoggedIn => Ev::LoggedIn,
        DesktopEv::BotReady { name, username } => Ev::BotReady { name, username },
        DesktopEv::BotSetupFailed => Ev::BotSetupFailed,
        DesktopEv::Harnesses { items } => Ev::Harnesses(items),
    }
}

/// Spawn the Telegram worker on its own named OS thread and return the
/// command sender. The callback is invoked from that worker thread.
pub fn spawn_worker(emit: Arc<dyn Fn(Ev) + Send + Sync>) -> mpsc::UnboundedSender<Cmd> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("verity-worker".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("verity-worker tokio runtime");
            rt.block_on(async move {
                // GUI commands -> shared backend commands.
                let (dtx, drx) = mpsc::unbounded_channel();
                let mut rx = rx;
                let fwd = tokio::spawn(async move {
                    while let Some(cmd) = rx.recv().await {
                        if dtx.send(to_desktop(cmd)).is_err() {
                            break;
                        }
                    }
                });
                // Shared backend events -> GUI events.
                let gui_emit = emit.clone();
                let d_emit: desktop::Emit = Arc::new(move |ev| {
                    gui_emit(from_desktop(ev));
                });
                desktop::run(
                    drx,
                    d_emit,
                    RunOptions { timers: true },
                )
                .await;
                fwd.abort();
            });
        })
        .expect("spawn verity-worker thread");
    tx
}

/// Read width and height from PNG IHDR bytes. Returns `None` unless the
/// bytes have the PNG magic and an IHDR chunk in the expected position.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

/// `HH:MM` UTC — enough to order a transcript at a glance without dragging
/// a date library in.
pub fn hhmm(unix: i64) -> String {
    let t = unix.rem_euclid(86_400);
    format!("{:02}:{:02}", t / 3600, (t % 3600) / 60)
}

/// Open `url` in the platform browser, ignoring launch errors.
pub fn open_url(url: &str) {
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let result = if cfg!(windows) {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    let _ = result;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_dimensions_reads_ihdr() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        assert_eq!(png_dimensions(&png), Some((640, 480)));
    }

    #[test]
    fn png_dimensions_rejects_non_png() {
        assert_eq!(png_dimensions(b"not a png"), None);
        let mut wrong_chunk = b"\x89PNG\r\n\x1a\n\0\0\0\x0dXXXX\0\0\0\0\0\0\0\0".to_vec();
        assert_eq!(png_dimensions(&wrong_chunk), None);
        wrong_chunk[0] = 0;
        assert_eq!(png_dimensions(&wrong_chunk), None);
    }

    #[test]
    fn hhmm_formats_utc_time() {
        assert_eq!(hhmm(0), "00:00");
        assert_eq!(hhmm(3_723), "01:02");
        assert_eq!(hhmm(86_399), "23:59");
        assert_eq!(hhmm(-1), "23:59");
    }
}

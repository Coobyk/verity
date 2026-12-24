//! `~/verity` layout: `config.toml`, `state.sqlite`, `tg.session`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// Best-effort 0600 on a file holding credentials (config, sqlite with
/// bot tokens, MTProto session). No-op off unix.
pub(crate) fn chmod_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    /// MTProto app credentials from https://my.telegram.org
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
    /// The owner's Telegram user id — only their DMs get answered.
    /// Normally resolved from the MTProto login (`self_id`); set it
    /// here (or via VERITY_OWNER_ID) to gate DMs with no user session.
    pub owner_id: Option<i64>,
    /// Binary used by the Pi harness (`pi` or `pirs`).
    pub pi_bin: Option<String>,
    /// Address the mobile-app JSON API binds to during `verity serve`
    /// (e.g. "0.0.0.0:8787"). Absent = API disabled.
    pub api_bind: Option<String>,
    /// Bearer token for that API — every route except /api/health
    /// requires it; absent = the API refuses everything.
    pub api_token: Option<String>,
    /// Model for real work turns. Absent = [`DEFAULT_WORK_MODEL`].
    pub work_model: Option<String>,
    /// Model for quick chitchat turns. Absent = [`DEFAULT_CHAT_MODEL`].
    pub chat_model: Option<String>,
    /// Native Telegram streaming mode: "off" (default), "draft", or "rich_draft".
    pub stream_replies: Option<String>,
    /// Public base URL used for MCP connect links (e.g. "http://my-vps:8787").
    pub public_url: Option<String>,
    /// Optional webhook secret (falls back to api_token if unset).
    pub webhook_secret: Option<String>,
    /// Optional custom voice transcription command template (e.g. "whisper-cli -m ... {input}").
    pub voice_cmd: Option<String>,
    /// Optional voice model override for the built-in CPU transcriber.
    pub voice_model: Option<String>,
}

pub const DEFAULT_WORK_MODEL: &str = "agentastic:code-free-high";
pub const DEFAULT_CHAT_MODEL: &str = "agentastic:code-free-low";
pub const DEFAULT_STREAM_REPLIES: &str = "off";

/// One user-editable settings key, shared by the CLI menu, the Telegram
/// `/settings` command, and the desktop GUIs.
pub struct SettingSpec {
    pub key: &'static str,
    pub label: &'static str,
    /// Masked in displays (api_hash, api_token).
    pub secret: bool,
    /// Default when unset, shown as a hint. Empty means no default.
    pub default: &'static str,
}

/// Every editable config field, in menu order.
pub const SETTINGS: &[SettingSpec] = &[
    SettingSpec { key: "work_model", label: "work model (subagents & heavy work)", secret: false, default: DEFAULT_WORK_MODEL },
    SettingSpec { key: "chat_model", label: "chat model (main conversation)", secret: false, default: DEFAULT_CHAT_MODEL },
    SettingSpec { key: "stream_replies", label: "native Telegram streaming (off|draft|rich_draft)", secret: false, default: DEFAULT_STREAM_REPLIES },
    SettingSpec { key: "public_url", label: "public base URL for MCP connect links", secret: false, default: "" },
    SettingSpec { key: "webhook_secret", label: "webhook secret (defaults to api_token)", secret: true, default: "" },
    SettingSpec { key: "voice_cmd", label: "custom voice transcription command", secret: false, default: "" },
    SettingSpec { key: "voice_model", label: "voice CPU model override", secret: false, default: "" },
    SettingSpec { key: "api_id", label: "Telegram api_id", secret: false, default: "" },
    SettingSpec { key: "api_hash", label: "Telegram api_hash", secret: true, default: "" },
    SettingSpec { key: "owner_id", label: "owner user id", secret: false, default: "" },
    SettingSpec { key: "pi_bin", label: "pi binary", secret: false, default: "pi" },
    SettingSpec { key: "api_bind", label: "API / webhook / MCP bind address", secret: false, default: "" },
    SettingSpec { key: "api_token", label: "API bearer token", secret: true, default: "" },
];

impl Config {
    pub fn home() -> Result<PathBuf> {
        if let Ok(h) = std::env::var("VERITY_HOME") {
            return Ok(PathBuf::from(h));
        }
        dirs::home_dir()
            .map(|h| h.join("verity"))
            .ok_or_else(|| Error::Config("cannot resolve home directory".into()))
    }

    fn path() -> Result<PathBuf> {
        Ok(Self::home()?.join("config.toml"))
    }

    pub fn session_path() -> Result<PathBuf> {
        Ok(Self::home()?.join("tg.session"))
    }

    pub fn db_path() -> Result<PathBuf> {
        Ok(Self::home()?.join("state.sqlite"))
    }

    /// Per-bot workspace directory: `<home>/bots/<slug>` (sanitized lowercase name).
    /// Each bot gets its own isolated folder (`bots/verity`, `bots/anotherbotity`, ...).
    pub fn bot_dir(bot_name: &str) -> Result<PathBuf> {
        let slug: String = bot_name
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-');
        let slug = if slug.is_empty() { "default" } else { slug };
        Ok(Self::home()?.join("bots").join(slug))
    }

    /// Per-bot Markdown history folder: `<bot_dir>/history`.
    pub fn bot_history_dir(bot_name: &str) -> Result<PathBuf> {
        Ok(Self::bot_dir(bot_name)?.join("history"))
    }

    /// Native Telegram streaming mode ("off", "draft", or "rich_draft").
    pub fn stream_replies(&self) -> &str {
        match self.stream_replies.as_deref().map(str::trim) {
            Some("draft") => "draft",
            Some("rich_draft") => "rich_draft",
            _ => DEFAULT_STREAM_REPLIES,
        }
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let s = std::fs::read_to_string(&path)?;
        toml::from_str(&s).map_err(|e| Error::Config(e.to_string()))
    }

    pub fn save(&self) -> Result<()> {
        let home = Self::home()?;
        std::fs::create_dir_all(&home)?;
        let s = toml::to_string_pretty(self).map_err(|e| Error::Config(e.to_string()))?;
        // credentials-adjacent: keep config owner-readable only
        let path = Self::path()?;
        std::fs::write(&path, s)?;
        chmod_private(&path);
        Ok(())
    }

    /// Effective work model: configured override or the default.
    pub fn work_model(&self) -> String {
        self.work_model.clone().unwrap_or_else(|| DEFAULT_WORK_MODEL.into())
    }

    /// Effective chat/fast-lane model: configured override or the default.
    pub fn chat_model(&self) -> String {
        self.chat_model.clone().unwrap_or_else(|| DEFAULT_CHAT_MODEL.into())
    }

    /// Current value of a settings key, `None` when unset.
    pub fn get(&self, key: &str) -> Option<String> {
        match key {
            "api_id" => self.api_id.map(|v| v.to_string()),
            "api_hash" => self.api_hash.clone(),
            "owner_id" => self.owner_id.map(|v| v.to_string()),
            "pi_bin" => self.pi_bin.clone(),
            "api_bind" => self.api_bind.clone(),
            "api_token" => self.api_token.clone(),
            "work_model" => self.work_model.clone(),
            "chat_model" => self.chat_model.clone(),
            "stream_replies" => self.stream_replies.clone(),
            "public_url" => self.public_url.clone(),
            "webhook_secret" => self.webhook_secret.clone(),
            "voice_cmd" => self.voice_cmd.clone(),
            "voice_model" => self.voice_model.clone(),
            _ => None,
        }
    }

    /// Set or clear (`None`) a settings key. Unknown keys are an error so
    /// typos never land silently.
    pub fn set(&mut self, key: &str, value: Option<String>) -> Result<()> {
        if !SETTINGS.iter().any(|s| s.key == key) {
            return Err(Error::Config(format!(
                "unknown setting '{key}' — try one of: {}",
                SETTINGS.iter().map(|s| s.key).collect::<Vec<_>>().join(", ")
            )));
        }
        match key {
            "api_id" => self.api_id = value.and_then(|v| v.parse().ok()),
            "api_hash" => self.api_hash = value,
            "owner_id" => self.owner_id = value.and_then(|v| v.parse().ok()),
            "pi_bin" => self.pi_bin = value,
            "api_bind" => self.api_bind = value,
            "api_token" => self.api_token = value,
            "work_model" => self.work_model = value,
            "chat_model" => self.chat_model = value,
            "stream_replies" => self.stream_replies = value,
            "public_url" => self.public_url = value,
            "webhook_secret" => self.webhook_secret = value,
            "voice_cmd" => self.voice_cmd = value,
            "voice_model" => self.voice_model = value,
            _ => unreachable!(),
        }
        Ok(())
    }

    /// Format every setting for display: `key = value (default …)`, with
    /// secrets masked to their last four characters.
    pub fn render_settings(&self) -> Vec<String> {
        SETTINGS
            .iter()
            .map(|spec| {
                let value = self.get(spec.key).map(|v| {
                    if spec.secret && v.len() > 4 {
                        format!("••••{}", &v[v.len() - 4..])
                    } else {
                        v
                    }
                });
                match (value, spec.default) {
                    (Some(v), _) => format!("{} = {v}", spec.key),
                    (None, "") => format!("{} = (unset)", spec.key),
                    (None, d) => format!("{} = {d} (default)", spec.key),
                }
            })
            .collect()
    }

    pub fn api_credentials(&self) -> Result<(i32, String)> {
        let id = self
            .api_id
            .or_else(|| std::env::var("TG_API_ID").ok().and_then(|v| v.parse().ok()));
        let hash = self
            .api_hash
            .clone()
            .or_else(|| std::env::var("TG_API_HASH").ok());
        match (id, hash) {
            (Some(id), Some(hash)) => Ok((id, hash)),
            _ => Err(Error::Config(
                "missing api_id/api_hash — set them via `verity config` or TG_API_ID/TG_API_HASH"
                    .into(),
            )),
        }
    }
}

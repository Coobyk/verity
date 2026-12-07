//! MCP server registry, ACP handoff serialization, and the short-lived
//! web connect flow used to add servers from a phone.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tracing::warn;

use crate::{Error, Result};

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpTransport {
    Http {
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    Sse {
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(flatten)]
    pub transport: McpTransport,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServer>,
}

impl McpConfig {
    pub fn path() -> Result<PathBuf> {
        Ok(crate::config::Config::home()?.join("mcp.json"))
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let s = std::fs::read_to_string(path)?;
        serde_json::from_str(&s).map_err(|e| Error::Config(format!("mcp.json: {e}")))
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path()?)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = serde_json::to_string_pretty(self).map_err(|e| Error::Config(e.to_string()))?;
        std::fs::write(path, s)?;
        crate::config::chmod_private(path);
        Ok(())
    }

    pub fn upsert(&mut self, server: McpServer) {
        match self.servers.iter_mut().find(|s| s.name == server.name) {
            Some(existing) => *existing = server,
            None => self.servers.push(server),
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.servers.len();
        self.servers.retain(|s| s.name != name);
        self.servers.len() != before
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        match self.servers.iter_mut().find(|s| s.name == name) {
            Some(server) => {
                server.enabled = enabled;
                true
            }
            None => false,
        }
    }
}

fn acp_headers(headers: &[(String, String)]) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

pub fn to_acp_json(cfg: &McpConfig) -> Vec<Value> {
    cfg.servers
        .iter()
        .filter(|server| server.enabled)
        .map(|server| match &server.transport {
            McpTransport::Http { url, headers } => json!({
                "name": server.name,
                "type": "http",
                "url": url,
                "headers": acp_headers(headers),
            }),
            McpTransport::Sse { url, headers } => json!({
                "name": server.name,
                "type": "sse",
                "url": url,
                "headers": acp_headers(headers),
            }),
            McpTransport::Stdio { command, args, env } => json!({
                "name": server.name,
                "command": command,
                "args": args,
                "env": acp_headers(env),
            }),
        })
        .collect()
}

pub fn acp_servers_for_session() -> Vec<Value> {
    McpConfig::load()
        .map(|cfg| to_acp_json(&cfg))
        .unwrap_or_default()
}

#[derive(Clone, Default)]
pub struct ConnectTokens {
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
}

impl ConnectTokens {
    pub fn issue(&self, ttl: Duration) -> String {
        let token = random_token();
        let expires = Instant::now() + ttl;
        let mut tokens = self.lock_tokens();
        tokens.retain(|_, expiry| *expiry > Instant::now());
        tokens.insert(token.clone(), expires);
        token
    }

    pub fn validate(&self, token: &str) -> bool {
        let now = Instant::now();
        let mut tokens = self.lock_tokens();
        tokens.retain(|_, expiry| *expiry > now);
        tokens.get(token).is_some_and(|expiry| *expiry > now)
    }

    pub fn connect_url(&self, base_url: &str, preset: Option<&str>) -> String {
        let token = self.issue(Duration::from_secs(15 * 60));
        let mut url = format!("{}/connect?t={token}", base_url.trim_end_matches('/'));
        if let Some(preset) = preset.filter(|p| !p.is_empty()) {
            url.push_str("&preset=");
            url.push_str(&url_encode(preset));
        }
        url
    }

    fn lock_tokens(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    fill_random(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn fill_random(buf: &mut [u8]) {
    if fill_os_random(buf) {
        return;
    }

    // Last-resort fallback for platforms where OS randomness is unavailable.
    // Linux (Verity's primary target) uses /dev/urandom above.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut x = (now.as_nanos() as u64)
        ^ u64::from(std::process::id()).rotate_left(23)
        ^ COUNTER.fetch_add(0x9e37_79b9, Ordering::Relaxed)
        ^ (buf.as_ptr() as usize as u64).rotate_left(31);
    for chunk in buf.chunks_mut(8) {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_ne_bytes()[..chunk.len()]);
    }
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .is_ok()
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    use std::ffi::c_void;

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, length: u32, flags: u32)
            -> i32;
    }
    if buf.len() > u32::MAX as usize {
        return false;
    }
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

#[cfg(not(any(unix, windows)))]
fn fill_os_random(_buf: &mut [u8]) -> bool {
    false
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct McpPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub url: &'static str,
    pub transport: &'static str,
    pub oauth: bool,
    pub description: &'static str,
}

pub const PRESETS: &[McpPreset] = &[
    McpPreset {
        id: "notion",
        label: "Notion",
        url: "https://mcp.notion.com/mcp",
        transport: "http",
        oauth: true,
        description: "Search, read, and update Notion pages and databases.",
    },
    McpPreset {
        id: "linear",
        label: "Linear",
        url: "https://mcp.linear.app/mcp",
        transport: "http",
        oauth: true,
        description: "Read and manage Linear issues, projects, and cycles.",
    },
    McpPreset {
        id: "github",
        label: "GitHub",
        url: "https://api.githubcopilot.com/mcp/",
        transport: "http",
        oauth: false,
        description: "GitHub repositories, issues, pull requests, and code search. A bearer token is usually the simplest auth.",
    },
    McpPreset {
        id: "cloudflare",
        label: "Cloudflare",
        url: "https://docs.mcp.cloudflare.com/mcp",
        transport: "http",
        oauth: true,
        description: "Cloudflare documentation and account tooling.",
    },
    McpPreset {
        id: "google-calendar",
        label: "Google Calendar",
        url: "https://calendarmcp.googleapis.com/mcp/v1",
        transport: "http",
        oauth: true,
        description: "List, create, update, and delete calendar events.",
    },
    McpPreset {
        id: "gmail",
        label: "Gmail",
        url: "https://gmailmcp.googleapis.com/mcp/v1",
        transport: "http",
        oauth: true,
        description: "Search, read, draft, and send Gmail messages.",
    },
    McpPreset {
        id: "slack",
        label: "Slack",
        url: "https://mcp.slack.com/mcp",
        transport: "http",
        oauth: true,
        description: "Slack messages and workspace context. Requires a registered Slack app.",
    },
    McpPreset {
        id: "custom",
        label: "Custom",
        url: "",
        transport: "http",
        oauth: false,
        description: "Any HTTP, SSE, or stdio MCP server.",
    },
];

pub async fn sync_to_devin_and_oauth(server: &McpServer) -> Result<Option<String>> {
    sync_to_devin_and_oauth_with_bin(server, "devin").await
}

async fn sync_to_devin_and_oauth_with_bin(
    server: &McpServer,
    devin: &str,
) -> Result<Option<String>> {
    add_to_devin(server, devin).await;
    if !remote_needs_login(server) {
        return Ok(None);
    }
    devin_login_url(server, devin).await
}

async fn add_to_devin(server: &McpServer, devin: &str) {
    let mut cmd = Command::new(devin);
    cmd.args(devin_add_args(server))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {}
        Ok(Ok(output)) => {
            warn!(server = %server.name, status = %output.status, "devin mcp add failed");
        }
        Ok(Err(e)) => warn!(server = %server.name, error = %e, "devin mcp add could not start"),
        Err(_) => warn!(server = %server.name, "devin mcp add timed out"),
    }
}

fn devin_add_args(server: &McpServer) -> Vec<String> {
    let mut args = vec![
        "mcp".to_string(),
        "add".to_string(),
        "--scope".to_string(),
        "user".to_string(),
    ];
    match &server.transport {
        McpTransport::Http { url, headers } => {
            args.extend([
                "--transport".into(),
                "http".into(),
                "--url".into(),
                url.clone(),
            ]);
            for (name, value) in headers {
                args.extend(["-H".into(), format!("{name}: {value}")]);
            }
            args.push(server.name.clone());
        }
        McpTransport::Sse { url, headers } => {
            args.extend([
                "--transport".into(),
                "sse".into(),
                "--url".into(),
                url.clone(),
            ]);
            for (name, value) in headers {
                args.extend(["-H".into(), format!("{name}: {value}")]);
            }
            args.push(server.name.clone());
        }
        McpTransport::Stdio {
            command,
            args: command_args,
            env,
        } => {
            for (name, value) in env {
                args.extend(["-e".into(), format!("{name}={value}")]);
            }
            args.push(server.name.clone());
            args.push("--".into());
            args.push(command.clone());
            args.extend(command_args.iter().cloned());
        }
    }
    args
}

fn remote_needs_login(server: &McpServer) -> bool {
    match &server.transport {
        McpTransport::Http { headers, .. } | McpTransport::Sse { headers, .. } => !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
        McpTransport::Stdio { .. } => false,
    }
}

async fn devin_login_url(server: &McpServer, devin: &str) -> Result<Option<String>> {
    let mut child = Command::new(devin)
        .args(["mcp", "login", &server.name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Other("devin login stdout was not piped".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::Other("devin login stderr was not piped".into()))?;

    let stdout_text = Arc::new(Mutex::new(String::new()));
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let readers = vec![
        spawn_output_reader(stdout, stdout_text.clone()),
        spawn_output_reader(stderr, stderr_text.clone()),
    ];

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut exit_status = None;
    let mut oauth_url: Option<String>;
    loop {
        oauth_url = extract_oauth_url(&read_sink(&stdout_text))
            .or_else(|| extract_oauth_url(&read_sink(&stderr_text)));
        if oauth_url.is_some() {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(e) => return Err(e.into()),
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    if oauth_url.is_none() && exit_status.is_some() {
        // Let the reader tasks drain whatever the process wrote just before exiting.
        tokio::time::sleep(Duration::from_millis(100)).await;
        oauth_url = extract_oauth_url(&read_sink(&stdout_text))
            .or_else(|| extract_oauth_url(&read_sink(&stderr_text)));
    }

    if let Some(url) = oauth_url {
        tokio::spawn(async move {
            let mut child = child;
            if tokio::time::timeout(Duration::from_secs(5 * 60), child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
            }
            let _ = child.wait().await;
            finish_readers(readers).await;
        });
        return Ok(Some(url));
    }

    let status = match exit_status {
        Some(status) => status,
        None => {
            let _ = child.start_kill();
            child.wait().await?
        }
    };
    finish_readers(readers).await;
    if status.success() {
        return Ok(None);
    }

    let stderr_tail = tail(&read_sink(&stderr_text), 500);
    let stdout_tail = tail(&read_sink(&stdout_text), 500);
    let detail = if !stderr_tail.is_empty() {
        stderr_tail
    } else if !stdout_tail.is_empty() {
        stdout_tail
    } else {
        "no output".to_string()
    };
    Err(Error::Other(format!(
        "devin mcp login '{}' failed ({status}): {detail}",
        server.name
    )))
}

fn spawn_output_reader<R>(mut reader: R, sink: Arc<Mutex<String>>) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => append_bounded(&sink, &buf[..n]),
            }
        }
    })
}

async fn finish_readers(readers: Vec<tokio::task::JoinHandle<()>>) {
    for reader in readers {
        let _ = tokio::time::timeout(Duration::from_millis(250), reader).await;
    }
}

fn append_bounded(sink: &Arc<Mutex<String>>, chunk: &[u8]) {
    const MAX: usize = 64 * 1024;
    let mut text = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    text.push_str(&String::from_utf8_lossy(chunk));
    if text.len() > MAX {
        let mut cut = text.len() - MAX;
        while cut < text.len() && !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
}

fn read_sink(sink: &Arc<Mutex<String>>) -> String {
    sink.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn extract_oauth_url(text: &str) -> Option<String> {
    for (start, _) in text.match_indices("https://") {
        let rest = &text[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(c, '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '}')
            })
            .unwrap_or(rest.len());
        let url = rest[..end]
            .trim_end_matches(['.', ',', ';', '!', '?'])
            .to_string();
        if url.len() <= "https://".len() {
            continue;
        }
        let lower = url.to_ascii_lowercase();
        if [
            "authorize",
            "authorization",
            "oauth",
            "auth",
            "login",
            "consent",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            return Some(url);
        }
    }
    None
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.trim().to_string();
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].trim().to_string()
}

pub fn render_connect_page(token: &str, preset: Option<&str>, servers: &[McpServer]) -> String {
    let selected = preset.unwrap_or("");
    let preset_options = PRESETS
        .iter()
        .map(|p| {
            format!(
                "<option value=\"{}\"{}>{}</option>",
                html_escape(p.id),
                if p.id == selected { " selected" } else { "" },
                html_escape(p.label)
            )
        })
        .collect::<String>();
    let server_rows = if servers.is_empty() {
        "<p class=\"empty\">No MCP servers configured yet.</p>".to_string()
    } else {
        format!(
            "<ul class=\"servers\">{}</ul>",
            servers.iter().map(server_row).collect::<String>()
        )
    };
    let presets_json =
        script_safe_json(&serde_json::to_value(PRESETS).unwrap_or_else(|_| json!([])));

    CONNECT_PAGE
        .replace("__TITLE__", "Connect MCP server")
        .replace("__TOKEN__", &html_escape(token))
        .replace("__PRESET_OPTIONS__", &preset_options)
        .replace("__SERVER_ROWS__", &server_rows)
        .replace("__PRESETS_JSON__", &presets_json)
}

fn server_row(server: &McpServer) -> String {
    let (kind, endpoint, secret_count) = match &server.transport {
        McpTransport::Http { url, headers } => ("http", url.clone(), headers.len()),
        McpTransport::Sse { url, headers } => ("sse", url.clone(), headers.len()),
        McpTransport::Stdio { command, env, .. } => ("stdio", command.clone(), env.len()),
    };
    let state = if server.enabled {
        "enabled"
    } else {
        "disabled"
    };
    format!(
        "<li><div class=\"server-head\"><strong>{}</strong><span class=\"badge\">{}</span><span class=\"badge {}\">{}</span></div><code>{}</code><div class=\"muted\">{} secret value{} stored — never shown here</div></li>",
        html_escape(&server.name),
        kind,
        state,
        state,
        html_escape(&endpoint),
        secret_count,
        if secret_count == 1 { "" } else { "s" }
    )
}

fn script_safe_json(value: &Value) -> String {
    value
        .to_string()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn parse_add_request(body: &[u8]) -> Result<McpServer> {
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|start| &body[start..])
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Err(Error::Config("empty MCP add request".into()));
    }
    if trimmed[0] == b'{' {
        let value: Value = serde_json::from_slice(trimmed)
            .map_err(|e| Error::Config(format!("invalid MCP add JSON: {e}")))?;
        parse_json_server(&value)
    } else {
        parse_form_server(trimmed)
    }
}

fn parse_json_server(value: &Value) -> Result<McpServer> {
    let mut object = value
        .as_object()
        .ok_or_else(|| Error::Config("MCP add JSON must be an object".into()))?;
    if !object.contains_key("name") {
        if let Some(inner) = object.get("server").and_then(Value::as_object) {
            object = inner;
        }
    }

    let name = required_json_string(object, "name")?;
    let enabled = match object.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => parse_bool(s)?,
        Some(_) => {
            return Err(Error::Config(
                "MCP field 'enabled' must be a boolean".into(),
            ))
        }
    };
    let kind = match object
        .get("transport")
        .or_else(|| object.get("type"))
        .and_then(Value::as_str)
    {
        Some(kind) => normalize_transport(kind)?,
        None if object.contains_key("command") => "stdio".to_string(),
        None => "http".to_string(),
    };

    match kind.as_str() {
        "http" | "sse" => {
            let url = required_json_string(object, "url")?;
            let headers = json_pairs(object.get("headers"), "headers")?;
            let transport = if kind == "http" {
                McpTransport::Http { url, headers }
            } else {
                McpTransport::Sse { url, headers }
            };
            Ok(McpServer {
                name: validate_name(&name)?,
                enabled,
                transport,
            })
        }
        "stdio" => {
            let command = required_json_string(object, "command")?;
            let args = json_args(object.get("args"))?;
            let env = json_pairs(object.get("env"), "env")?;
            Ok(McpServer {
                name: validate_name(&name)?,
                enabled,
                transport: McpTransport::Stdio { command, args, env },
            })
        }
        _ => Err(Error::Config(
            "MCP transport must be http, sse, or stdio".into(),
        )),
    }
}

fn required_json_string(object: &serde_json::Map<String, Value>, key: &str) -> Result<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Error::Config(format!("MCP field '{key}' is required")))
}

fn json_pairs(value: Option<&Value>, field: &str) -> Result<Vec<(String, String)>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                scalar_string(v).map(|v| (k.clone(), v)).ok_or_else(|| {
                    Error::Config(format!("MCP field '{field}' values must be strings"))
                })
            })
            .collect(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Array(pair) if pair.len() == 2 => {
                    match (scalar_string(&pair[0]), scalar_string(&pair[1])) {
                        (Some(k), Some(v)) => Ok((k, v)),
                        _ => Err(Error::Config(format!(
                            "MCP field '{field}' pairs must contain strings"
                        ))),
                    }
                }
                Value::Object(pair) => {
                    let key = pair
                        .get("name")
                        .or_else(|| pair.get("key"))
                        .and_then(Value::as_str);
                    let value = pair.get("value").and_then(scalar_string);
                    match (key, value) {
                        (Some(k), Some(v)) => Ok((k.to_string(), v)),
                        _ => Err(Error::Config(format!(
                            "MCP field '{field}' objects need name/value"
                        ))),
                    }
                }
                _ => Err(Error::Config(format!("MCP field '{field}' has a bad pair"))),
            })
            .collect(),
        Value::String(s) => parse_kv_lines(s),
        _ => Err(Error::Config(format!(
            "MCP field '{field}' must be an object or list"
        ))),
    }
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn json_args(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| Error::Config("MCP args must be strings".into()))
            })
            .collect(),
        Value::String(s) => split_shell_words(s),
        _ => Err(Error::Config("MCP args must be a list or string".into())),
    }
}

fn parse_form_server(body: &[u8]) -> Result<McpServer> {
    let text = std::str::from_utf8(body)
        .map_err(|_| Error::Config("MCP form body is not valid UTF-8".into()))?;
    let mut pairs = Vec::new();
    for part in text.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((form_decode(key)?, form_decode(value)?));
    }
    let field = |key: &str| {
        pairs
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let name = field("name")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::Config("MCP field 'name' is required".into()))?;
    let kind = field("transport")
        .or_else(|| field("type"))
        .as_deref()
        .map(normalize_transport)
        .transpose()?
        .unwrap_or_else(|| {
            if field("command").is_some() {
                "stdio".into()
            } else {
                "http".into()
            }
        });
    let enabled = field("enabled")
        .as_deref()
        .map(parse_bool)
        .transpose()?
        .unwrap_or(true);

    match kind.as_str() {
        "http" | "sse" => {
            let url = field("url")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Error::Config("MCP field 'url' is required".into()))?;
            let headers = parse_kv_lines(&field("headers").unwrap_or_default())?;
            let transport = if kind == "http" {
                McpTransport::Http { url, headers }
            } else {
                McpTransport::Sse { url, headers }
            };
            Ok(McpServer {
                name: validate_name(&name)?,
                enabled,
                transport,
            })
        }
        "stdio" => {
            let command = field("command")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Error::Config("MCP field 'command' is required".into()))?;
            let args = split_shell_words(&field("args").unwrap_or_default())?;
            let env = parse_kv_lines(&field("env").unwrap_or_default())?;
            Ok(McpServer {
                name: validate_name(&name)?,
                enabled,
                transport: McpTransport::Stdio { command, args, env },
            })
        }
        _ => Err(Error::Config(
            "MCP transport must be http, sse, or stdio".into(),
        )),
    }
}

fn normalize_transport(kind: &str) -> Result<String> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "http" | "streamable-http" | "streamable_http" => Ok("http".into()),
        "sse" => Ok("sse".into()),
        "stdio" | "command" => Ok("stdio".into()),
        _ => Err(Error::Config(
            "MCP transport must be http, sse, or stdio".into(),
        )),
    }
}

fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Config("MCP server name is required".into()));
    }
    if name.len() > 64 {
        return Err(Error::Config(
            "MCP server name is too long (max 64 chars)".into(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(Error::Config(
            "MCP server name may only contain letters, numbers, '-', '_' and '.'".into(),
        ));
    }
    Ok(name.to_string())
}

fn parse_bool(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::Config(
            "MCP enabled value must be true or false".into(),
        )),
    }
}

fn parse_kv_lines(raw: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let separator = match (line.find('='), line.find(':')) {
            (Some(eq), Some(colon)) => Some(eq.min(colon)),
            (Some(eq), None) => Some(eq),
            (None, Some(colon)) => Some(colon),
            (None, None) => None,
        }
        .ok_or_else(|| {
            Error::Config("MCP header/env lines must be NAME=value or Name: value".into())
        })?;
        let (key, value) = line.split_at(separator);
        let value = value[1..].trim();
        let key = key.trim();
        if key.is_empty() {
            return Err(Error::Config(
                "MCP header/env names must not be empty".into(),
            ));
        }
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut has_word = false;

    for c in input.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            has_word = true;
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
            has_word = true;
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
            has_word = true;
        } else if c.is_whitespace() {
            if has_word {
                words.push(std::mem::take(&mut current));
                has_word = false;
            }
        } else {
            current.push(c);
            has_word = true;
        }
    }
    if escaped {
        return Err(Error::Config(
            "MCP args end with a trailing backslash".into(),
        ));
    }
    if quote.is_some() {
        return Err(Error::Config("MCP args have an unterminated quote".into()));
    }
    if has_word {
        words.push(current);
    }
    Ok(words)
}

fn form_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(Error::Config("bad percent encoding in MCP form".into()));
                }
                let hi = hex_value(bytes[i + 1])?;
                let lo = hex_value(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| Error::Config("MCP form body is not valid UTF-8".into()))
}

fn hex_value(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Error::Config("bad percent encoding in MCP form".into())),
    }
}

pub fn sanitized_servers_json(servers: &[McpServer]) -> Value {
    Value::Array(
        servers
            .iter()
            .map(|server| match &server.transport {
                McpTransport::Http { url, headers } => json!({
                    "name": server.name,
                    "enabled": server.enabled,
                    "type": "http",
                    "url": url,
                    "headers": sanitized_pairs(headers),
                }),
                McpTransport::Sse { url, headers } => json!({
                    "name": server.name,
                    "enabled": server.enabled,
                    "type": "sse",
                    "url": url,
                    "headers": sanitized_pairs(headers),
                }),
                McpTransport::Stdio { command, args, env } => json!({
                    "name": server.name,
                    "enabled": server.enabled,
                    "type": "stdio",
                    "command": command,
                    "args": args,
                    "env": sanitized_pairs(env),
                }),
            })
            .collect(),
    )
}

fn sanitized_pairs(pairs: &[(String, String)]) -> Vec<Value> {
    pairs
        .iter()
        .map(|(name, _)| json!({ "name": name, "value": "••••", "masked": true }))
        .collect()
}

const CONNECT_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>__TITLE__</title>
<style>
:root{color-scheme:dark;--bg:#0b0f14;--panel:#121923;--panel2:#172230;--text:#e8eef6;--muted:#93a3b6;--line:#263446;--accent:#69a8ff;--accent2:#8dffb0;--danger:#ff7b8a}
*{box-sizing:border-box}body{margin:0;background:radial-gradient(circle at top,#152238 0,#0b0f14 42rem);color:var(--text);font:16px/1.45 system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}main{width:min(760px,100%);margin:0 auto;padding:28px 14px 48px}.hero{margin:12px 0 22px}.eyebrow{color:var(--accent2);font-size:.78rem;font-weight:700;letter-spacing:.12em;text-transform:uppercase}h1{font-size:clamp(1.8rem,7vw,2.7rem);line-height:1.05;margin:.25rem 0}.muted,.empty{color:var(--muted)}.card{background:color-mix(in srgb,var(--panel) 92%,black);border:1px solid var(--line);border-radius:18px;padding:18px;margin:14px 0;box-shadow:0 18px 60px #0006}.grid{display:grid;gap:12px}label{display:grid;gap:6px;color:var(--muted);font-size:.9rem}input,select,textarea{width:100%;border:1px solid var(--line);border-radius:12px;background:#0d141e;color:var(--text);padding:12px;font:inherit;font-size:16px}textarea{min-height:88px;resize:vertical}input:focus,select:focus,textarea:focus{outline:2px solid #69a8ff55;border-color:var(--accent)}.row{display:grid;grid-template-columns:1fr 1fr;gap:12px}.check{display:flex;align-items:center;gap:9px}.check input{width:auto}button{width:100%;border:0;border-radius:14px;background:linear-gradient(135deg,#4d8dff,#7c63ff);color:white;padding:14px 16px;font:inherit;font-weight:800;cursor:pointer}button:active{transform:translateY(1px)}.hint{border-left:3px solid var(--accent);padding:8px 10px;background:#69a8ff12;border-radius:8px}.servers{list-style:none;margin:0;padding:0;display:grid;gap:10px}.servers li{background:var(--panel2);border:1px solid var(--line);border-radius:13px;padding:11px}.server-head{display:flex;align-items:center;gap:7px;flex-wrap:wrap}.badge{font-size:.72rem;color:#c8d5e5;border:1px solid var(--line);border-radius:999px;padding:2px 7px}.badge.enabled{color:var(--accent2)}.badge.disabled{color:var(--danger)}code{display:block;color:#b9c9dd;overflow-wrap:anywhere;margin:7px 0 4px}.hidden{display:none!important}.fine{font-size:.82rem}@media(max-width:560px){.row{grid-template-columns:1fr}.card{padding:15px;border-radius:15px}}
</style>
</head>
<body>
<main>
  <div class="hero">
    <div class="eyebrow">Verity connect</div>
    <h1>Add an MCP server</h1>
    <p class="muted">This link is short-lived. Secrets you type are stored locally in <code>mcp.json</code> and are never rendered back into this page.</p>
  </div>

  <section class="card">
    <h2>Configured servers</h2>
    __SERVER_ROWS__
  </section>

  <section class="card">
    <form method="post" autocomplete="off">
      <input type="hidden" name="token" value="__TOKEN__">
      <input type="hidden" name="enabled" value="0">
      <div class="grid">
        <label>Preset
          <select id="preset" name="preset">__PRESET_OPTIONS__</select>
        </label>
        <p id="preset-note" class="hint fine"></p>
        <div class="row">
          <label>Server name
            <input name="name" id="name" required maxlength="64" pattern="[A-Za-z0-9._-]+" placeholder="notion">
          </label>
          <label>Transport
            <select name="transport" id="transport">
              <option value="http">Streamable HTTP</option>
              <option value="sse">SSE</option>
              <option value="stdio">stdio command</option>
            </select>
          </label>
        </div>
        <label id="url-row">URL
          <input name="url" id="url" inputmode="url" placeholder="https://example.com/mcp">
        </label>
        <div id="stdio-fields" class="grid hidden">
          <label>Command
            <input name="command" id="command" placeholder="npx">
          </label>
          <label>Arguments
            <textarea name="args" id="args" placeholder="-y @modelcontextprotocol/server-filesystem ~/docs"></textarea>
          </label>
          <label>Environment, one per line
            <textarea name="env" id="env" placeholder="API_KEY=…"></textarea>
          </label>
        </div>
        <label id="headers-row">Headers, one per line
          <textarea name="headers" id="headers" placeholder="Authorization: Bearer …"></textarea>
        </label>
        <label class="check"><input type="checkbox" name="enabled" value="1" checked> Enable immediately</label>
        <button type="submit">Connect server</button>
        <p class="muted fine">OAuth presets open a provider authorization link after the server is registered. For token-based servers, paste the token in the headers box.</p>
      </div>
    </form>
  </section>
</main>
<script>
const presets = __PRESETS_JSON__;
const preset = document.getElementById('preset');
const transport = document.getElementById('transport');
const urlRow = document.getElementById('url-row');
const stdioFields = document.getElementById('stdio-fields');
const headersRow = document.getElementById('headers-row');
const note = document.getElementById('preset-note');
const nameInput = document.getElementById('name');
const urlInput = document.getElementById('url');
function updateTransport() {
  const stdio = transport.value === 'stdio';
  urlRow.classList.toggle('hidden', stdio);
  headersRow.classList.toggle('hidden', stdio);
  stdioFields.classList.toggle('hidden', !stdio);
}
function applyPreset(fill) {
  const p = presets.find(x => x.id === preset.value);
  note.textContent = p ? (p.description + (p.oauth ? ' OAuth sign-in will be offered after saving.' : '')) : '';
  if (!p) return;
  transport.value = p.transport || 'http';
  if (fill) {
    if (!nameInput.value || presets.some(x => x.id === nameInput.value)) nameInput.value = p.id === 'custom' ? '' : p.id;
    if (p.url) urlInput.value = p.url;
  }
  updateTransport();
}
preset.addEventListener('change', () => applyPreset(true));
transport.addEventListener('change', updateTransport);
applyPreset(true);
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn http_server() -> McpServer {
        McpServer {
            name: "notion".into(),
            enabled: true,
            transport: McpTransport::Http {
                url: "https://mcp.notion.com/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer secret-token".into())],
            },
        }
    }

    fn stdio_server() -> McpServer {
        McpServer {
            name: "fs".into(),
            enabled: true,
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec![
                    "-y".into(),
                    "@modelcontextprotocol/server-filesystem".into(),
                ],
                env: vec![("API_KEY".into(), "env-secret".into())],
            },
        }
    }

    #[test]
    fn config_round_trip_save_load_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("mcp.json");
        let mut cfg = McpConfig::default();
        cfg.upsert(http_server());
        cfg.upsert(stdio_server());
        cfg.save_to(&path).unwrap();

        let loaded = McpConfig::load_from(&path).unwrap();
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn missing_config_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            McpConfig::load_from(&dir.path().join("missing.json")).unwrap(),
            McpConfig::default()
        );
    }

    #[test]
    fn upsert_remove_and_set_enabled() {
        let mut cfg = McpConfig::default();
        cfg.upsert(http_server());
        cfg.upsert(McpServer {
            name: "notion".into(),
            enabled: false,
            ..http_server()
        });
        assert_eq!(cfg.servers.len(), 1);
        assert!(!cfg.servers[0].enabled);
        assert!(cfg.set_enabled("notion", true));
        assert!(cfg.servers[0].enabled);
        assert!(!cfg.set_enabled("missing", false));
        assert!(!cfg.remove("missing"));
        assert!(cfg.remove("notion"));
        assert!(cfg.servers.is_empty());
    }

    #[test]
    fn serde_uses_flat_type_tagged_transport() {
        let value = serde_json::to_value(http_server()).unwrap();
        assert_eq!(value["type"], "http");
        assert_eq!(value["url"], "https://mcp.notion.com/mcp");
        assert_eq!(
            value["headers"],
            json!([["Authorization", "Bearer secret-token"]])
        );
        let round: McpServer = serde_json::from_value(value).unwrap();
        assert_eq!(round, http_server());
    }

    #[test]
    fn acp_json_exact_shapes_and_disabled_filtering() {
        let mut cfg = McpConfig {
            servers: vec![http_server(), stdio_server()],
        };
        cfg.set_enabled("fs", false);
        let acp = to_acp_json(&cfg);
        assert_eq!(acp.len(), 1);
        assert_eq!(
            acp[0],
            json!({
                "name": "notion",
                "type": "http",
                "url": "https://mcp.notion.com/mcp",
                "headers": [{"name": "Authorization", "value": "Bearer secret-token"}],
            })
        );

        cfg.set_enabled("fs", true);
        let acp = to_acp_json(&cfg);
        assert_eq!(
            acp[1],
            json!({
                "name": "fs",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem"],
                "env": [{"name": "API_KEY", "value": "env-secret"}],
            })
        );
    }

    #[test]
    fn connect_tokens_validate_expire_and_url_encode() {
        let tokens = ConnectTokens::default();
        let token = tokens.issue(Duration::from_secs(60));
        assert!(token.len() >= 40);
        assert!(token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')));
        assert!(tokens.validate(&token));
        assert!(!tokens.validate("wrong"));

        let expired = tokens.issue(Duration::ZERO);
        assert!(!tokens.validate(&expired));

        let url = tokens.connect_url("http://127.0.0.1:8787/", Some("google calendar"));
        assert!(url.starts_with("http://127.0.0.1:8787/connect?t="), "{url}");
        assert!(url.ends_with("&preset=google%20calendar"), "{url}");
        let token = url.split("t=").nth(1).unwrap().split('&').next().unwrap();
        assert!(tokens.validate(token));
    }

    #[test]
    fn preset_catalog_covers_required_entries() {
        let ids = PRESETS.iter().map(|p| p.id).collect::<Vec<_>>();
        for required in [
            "notion",
            "linear",
            "github",
            "cloudflare",
            "google-calendar",
            "gmail",
            "slack",
            "custom",
        ] {
            assert!(ids.contains(&required), "missing {required}");
        }
        assert_eq!(
            PRESETS.iter().find(|p| p.id == "notion").unwrap().url,
            "https://mcp.notion.com/mcp"
        );
        assert_eq!(
            PRESETS.iter().find(|p| p.id == "linear").unwrap().url,
            "https://mcp.linear.app/mcp"
        );
        assert_eq!(
            PRESETS.iter().find(|p| p.id == "github").unwrap().url,
            "https://api.githubcopilot.com/mcp/"
        );
        assert_eq!(
            PRESETS.iter().find(|p| p.id == "cloudflare").unwrap().url,
            "https://docs.mcp.cloudflare.com/mcp"
        );
    }

    #[test]
    fn parse_form_http_server() {
        let body = "name=notion&transport=http&url=https%3A%2F%2Fmcp.notion.com%2Fmcp&headers=Authorization%3A+Bearer+secret%0AX-Test%3Dyes&enabled=1";
        let server = parse_add_request(body.as_bytes()).unwrap();
        assert_eq!(server.name, "notion");
        assert!(server.enabled);
        match server.transport {
            McpTransport::Http { url, headers } => {
                assert_eq!(url, "https://mcp.notion.com/mcp");
                assert_eq!(
                    headers,
                    vec![
                        ("Authorization".into(), "Bearer secret".into()),
                        ("X-Test".into(), "yes".into()),
                    ]
                );
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn kv_lines_split_at_the_first_separator_so_values_may_contain_equals() {
        assert_eq!(
            parse_kv_lines("Authorization: Bearer abc==\nKEY=value:with=chars").unwrap(),
            vec![
                ("Authorization".into(), "Bearer abc==".into()),
                ("KEY".into(), "value:with=chars".into()),
            ]
        );
    }

    #[test]
    fn parse_form_stdio_server_with_shell_like_args() {
        let body = "name=fs&transport=stdio&command=npx&args=-y+%40mcp%2Ffs+%22some+path%22&env=API_KEY%3Dsecret%0AOTHER%3D1&enabled=0";
        let server = parse_add_request(body.as_bytes()).unwrap();
        assert!(!server.enabled);
        match server.transport {
            McpTransport::Stdio { command, args, env } => {
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "@mcp/fs", "some path"]);
                assert_eq!(
                    env,
                    vec![
                        ("API_KEY".into(), "secret".into()),
                        ("OTHER".into(), "1".into())
                    ]
                );
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn parse_json_accepts_canonical_and_flexible_shapes() {
        let canonical = serde_json::to_vec(&json!({
            "name": "fs",
            "enabled": true,
            "type": "stdio",
            "command": "npx",
            "args": ["-y", "pkg"],
            "env": [["A", "1"]]
        }))
        .unwrap();
        let server = parse_add_request(&canonical).unwrap();
        assert!(matches!(server.transport, McpTransport::Stdio { .. }));

        let flexible = br#"{
            "name": "linear",
            "transport": "sse",
            "url": "https://mcp.linear.app/sse",
            "headers": {"Authorization": "Bearer flexible-secret"}
        }"#;
        let server = parse_add_request(flexible).unwrap();
        match server.transport {
            McpTransport::Sse { headers, .. } => {
                assert_eq!(
                    headers,
                    vec![("Authorization".into(), "Bearer flexible-secret".into())]
                );
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn parse_rejects_bad_input_without_echoing_secret_values() {
        let err = parse_add_request(
            b"name=x&transport=http&url=https%3A%2F%2Fx&headers=Authorization+supersecret",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("NAME=value"), "{msg}");
        assert!(!msg.contains("supersecret"), "{msg}");

        assert!(parse_add_request(b"").is_err());
        assert!(parse_add_request(b"{").is_err());
        assert!(
            parse_add_request(br#"{"name":"bad name!","type":"http","url":"https://x"}"#).is_err()
        );
    }

    #[test]
    fn sanitized_json_masks_header_and_env_values() {
        let value = sanitized_servers_json(&[http_server(), stdio_server()]);
        let text = value.to_string();
        assert!(!text.contains("secret-token"), "{text}");
        assert!(!text.contains("env-secret"), "{text}");
        assert_eq!(value[0]["headers"][0]["name"], "Authorization");
        assert_eq!(value[0]["headers"][0]["masked"], true);
        assert_eq!(value[1]["env"][0]["name"], "API_KEY");
    }

    #[test]
    fn connect_page_is_mobile_dark_and_never_contains_secret_values() {
        let html =
            render_connect_page("token123", Some("notion"), &[http_server(), stdio_server()]);
        assert!(html.contains("viewport"));
        assert!(html.contains("color-scheme:dark"));
        assert!(html.contains("token123"));
        assert!(html.contains("Notion"));
        assert!(html.contains("mcp.notion.com"));
        assert!(!html.contains("secret-token"));
        assert!(!html.contains("env-secret"));
        assert!(!html.contains("Bearer secret"));
    }

    #[test]
    fn connect_page_escapes_server_html() {
        let mut server = http_server();
        server.name = "x<script>".into();
        server.transport = McpTransport::Http {
            url: "https://example.com/<x>".into(),
            headers: vec![("Authorization".into(), "secret".into())],
        };
        let html = render_connect_page("t", None, &[server]);
        assert!(html.contains("x&lt;script&gt;"));
        assert!(!html.contains("x<script>"));
    }

    #[test]
    fn oauth_url_extraction_prefers_authorize_and_trims_punctuation() {
        let text = "server https://mcp.example.com/mcp\nopen https://provider.example.com/oauth/authorize?client_id=abc&state=xyz.\n";
        assert_eq!(
            extract_oauth_url(text).unwrap(),
            "https://provider.example.com/oauth/authorize?client_id=abc&state=xyz"
        );
        assert_eq!(extract_oauth_url("no url"), None);
        let ansi = "open \u{1b}[32mhttps://auth.example.com/authorize?x=1\u{1b}[0m now";
        assert_eq!(
            extract_oauth_url(ansi).unwrap(),
            "https://auth.example.com/authorize?x=1"
        );
    }

    #[test]
    fn shell_word_split_supports_quotes_and_rejects_unterminated() {
        assert_eq!(
            split_shell_words("-y 'two words' plain\\\"x").unwrap(),
            vec!["-y", "two words", "plain\"x"]
        );
        assert!(split_shell_words("'unterminated").is_err());
    }

    #[test]
    fn devin_add_args_cover_all_transports() {
        let args = devin_add_args(&http_server());
        assert!(args.windows(2).any(|w| w == ["--scope", "user"]));
        assert!(args.windows(2).any(|w| w == ["--transport", "http"]));
        assert!(args
            .iter()
            .any(|a| a == "Authorization: Bearer secret-token"));
        assert_eq!(args.last().unwrap(), "notion");

        let args = devin_add_args(&stdio_server());
        assert!(args.iter().any(|a| a == "API_KEY=env-secret"));
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1], "npx");
        assert_eq!(args[sep + 2], "-y");
    }

    #[cfg(unix)]
    async fn write_fake_devin(script: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("devin");
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, bin)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_extracts_oauth_url_from_devin_login() {
        let (_dir, bin) = write_fake_devin(
            r#"if [ "$2" = add ]; then exit 0; fi
if [ "$2" = login ]; then echo 'open https://provider.example.com/oauth/authorize?client_id=abc'; exit 0; fi
exit 1"#,
        )
        .await;
        let mut server = http_server();
        server.transport = McpTransport::Http {
            url: "https://mcp.notion.com/mcp".into(),
            headers: vec![],
        };
        let url = sync_to_devin_and_oauth_with_bin(&server, bin.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            url.as_deref(),
            Some("https://provider.example.com/oauth/authorize?client_id=abc")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_skips_login_when_authorization_header_exists() {
        let (_dir, bin) = write_fake_devin(
            r#"if [ "$2" = add ]; then exit 0; fi
echo 'login should not run' >&2
exit 9"#,
        )
        .await;
        assert_eq!(
            sync_to_devin_and_oauth_with_bin(&http_server(), bin.to_str().unwrap())
                .await
                .unwrap(),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_returns_none_for_successful_login_without_url() {
        let (_dir, bin) = write_fake_devin(
            r#"if [ "$2" = add ]; then exit 0; fi
if [ "$2" = login ]; then echo 'already authenticated'; exit 0; fi
exit 1"#,
        )
        .await;
        let mut server = http_server();
        server.transport = McpTransport::Http {
            url: "https://mcp.notion.com/mcp".into(),
            headers: vec![],
        };
        assert_eq!(
            sync_to_devin_and_oauth_with_bin(&server, bin.to_str().unwrap())
                .await
                .unwrap(),
            None
        );
    }
}

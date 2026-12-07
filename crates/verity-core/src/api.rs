//! Authenticated JSON API for the mobile companion app. `verity serve`
//! binds it when `api_bind` is set in config.toml; every `/api` route except
//! `/api/health` needs `Authorization: Bearer <api_token>` — with no
//! token configured the API refuses everything (never run it open).
//! Webhook and MCP-connect routes use their own short-lived/shared secrets.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

use crate::botapi::BotApi;
use crate::mcp::{McpConfig, McpServer};
use crate::mtproto::Tg;
use crate::store::{Bot, Store};
use crate::{Error, Result};

/// Shared handler state — everything a route needs besides the request.
pub struct Api {
    /// User-side session the API reads and writes Telegram through.
    pub tg: Option<Arc<Tg>>,
    /// sqlite path — opened per request, like the bridge's `db_call`.
    pub db: PathBuf,
    /// Bearer token from `api_token`; `None` refuses all but /api/health.
    pub token: Option<String>,
    pub webhook_secret: Option<String>,
    pub webhook_tx: Option<crate::webhooks::WebhookTx>,
    pub connect_tokens: crate::mcp::ConnectTokens,
}

type Resp = Response<Full<Bytes>>;

static MCP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn reply(status: StatusCode, body: Value) -> Resp {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("static response")
}

fn html(status: StatusCode, body: impl Into<String>) -> Resp {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Full::new(Bytes::from(body.into())))
        .expect("static response")
}

fn fail(status: StatusCode, e: impl std::fmt::Display) -> Resp {
    reply(status, json!({ "error": e.to_string() }))
}

/// Upstream (MTProto/Bot API/sqlite) failure — the bridge is alive but
/// Telegram isn't cooperating right now.
fn respond(r: Result<Value>) -> Resp {
    match r {
        Ok(v) => reply(StatusCode::OK, v),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

/// Accept connections forever — run under `tokio::spawn` from `serve`.
pub async fn serve(bind: &str, api: Api) -> Result<()> {
    let listener = TcpListener::bind(bind).await?;
    info!(addr = %bind, "api listening");
    let api = Arc::new(api);
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                warn!(error = %e, "api accept failed");
                continue;
            }
        };
        let api = api.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| {
                let api = api.clone();
                async move { Ok::<_, std::convert::Infallible>(route(api, req).await) }
            });
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await
            {
                debug!(error = %e, "api connection ended");
            }
        });
    }
}

async fn route(api: Arc<Api>, req: Request<Incoming>) -> Resp {
    // The health probe stays open — the only unauthenticated route.
    if req.method() == Method::GET && req.uri().path() == "/api/health" {
        return reply(StatusCode::OK, json!({ "ok": true }));
    }

    // Clone the routing inputs so handlers can move `req` (for
    // `into_body`) — a scrutinee borrow would outlive the match.
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();

    if method == Method::POST {
        match segs.as_slice() {
            ["api", "webhook"] => return webhook(api, req, None).await,
            ["api", "webhook", bot] => return webhook(api, req, Some(decode_component(bot))).await,
            _ => {}
        }
    }

    if segs.first() == Some(&"connect") {
        return connect(api, req).await;
    }

    if !bearer_authorized(api.token.as_deref(), req.headers()) {
        return fail(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    match (method, segs.as_slice()) {
        (Method::GET, ["api", "dms"]) => match &api.tg {
            Some(tg) => respond(dms(&api, tg).await),
            None => fail(StatusCode::SERVICE_UNAVAILABLE, "mtproto unavailable"),
        },
        (Method::GET, ["api", "dms", uid, "messages"]) => match uid.parse::<i64>() {
            Ok(uid) => match &api.tg {
                Some(tg) => dm_history(tg, uid, limit(&req)).await,
                None => fail(StatusCode::SERVICE_UNAVAILABLE, "mtproto unavailable"),
            },
            Err(_) => fail(StatusCode::BAD_REQUEST, "bad user id"),
        },
        (Method::POST, ["api", "messages"]) => send(api, req).await,
        _ => fail(StatusCode::NOT_FOUND, "not found"),
    }
}

fn bearer_authorized(expected: Option<&str>, headers: &HeaderMap) -> bool {
    let Some(expected) = expected.filter(|token| !token.is_empty()) else {
        return false;
    };
    let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && token.trim() == expected
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn webhook_secret_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-webhook-secret")
        .and_then(|value| value.to_str().ok())
}

async fn webhook(api: Arc<Api>, req: Request<Incoming>, bot: Option<String>) -> Resp {
    let query = QueryParams::parse(req.uri().query());
    let auth_header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let webhook_header = webhook_secret_header(req.headers()).map(str::to_string);
    let expected = api.webhook_secret.as_deref().or(api.token.as_deref());
    if !crate::webhooks::verify_secret(
        expected,
        auth_header.as_deref(),
        webhook_header.as_deref(),
        query.get("secret"),
    ) {
        return fail(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let Some(tx) = api.webhook_tx.as_ref() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "webhook queue unavailable");
    };
    if tx.is_closed() {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "webhook queue unavailable");
    }

    let headers = header_pairs(req.headers());
    let body = match collect_body(req).await {
        Ok(body) => body,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let event = crate::webhooks::parse_webhook(bot, &headers, &body, now_secs());
    if tx.send(event).is_err() {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "webhook queue unavailable");
    }
    reply(StatusCode::ACCEPTED, json!({ "ok": true, "queued": true }))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn connect(api: Arc<Api>, req: Request<Incoming>) -> Resp {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    let query = QueryParams::parse(req.uri().query());
    let token = query.get("t").map(str::to_string);
    let browser_form = matches!(segs.as_slice(), ["connect"]);
    let valid = token
        .as_deref()
        .is_some_and(|token| api.connect_tokens.validate(token));
    if !valid {
        return connect_unauthorized(browser_form);
    }
    let token = token.unwrap_or_default();

    match (method, segs.as_slice()) {
        (Method::GET, ["connect"]) => connect_page(&token, query.get("preset")),
        (Method::POST, ["connect"]) => connect_add(req, true, &token).await,
        (Method::GET, ["connect", "api", "servers"]) => connect_servers().await,
        (Method::POST, ["connect", "api", "servers"]) => connect_add(req, false, &token).await,
        (Method::POST, ["connect", "api", "servers", name, "toggle"]) => {
            connect_toggle(req, &decode_component(name)).await
        }
        (Method::DELETE, ["connect", "api", "servers", name]) => {
            connect_remove(&decode_component(name)).await
        }
        _ => fail(StatusCode::NOT_FOUND, "not found"),
    }
}

fn connect_unauthorized(browser_form: bool) -> Resp {
    if browser_form {
        html(
            StatusCode::UNAUTHORIZED,
            "<!doctype html><meta charset=\"utf-8\"><title>Connect link expired</title><p>This MCP connect link is missing or expired. Ask Verity for a fresh one.</p>",
        )
    } else {
        fail(StatusCode::UNAUTHORIZED, "connect token missing or expired")
    }
}

fn connect_page(token: &str, preset: Option<&str>) -> Resp {
    match McpConfig::load() {
        Ok(cfg) => html(
            StatusCode::OK,
            crate::mcp::render_connect_page(token, preset, &cfg.servers),
        ),
        Err(e) => html(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "<!doctype html><meta charset=\"utf-8\"><title>MCP configuration error</title><p>{}</p>",
                escape_html(&e.to_string())
            ),
        ),
    }
}

async fn connect_servers() -> Resp {
    let _guard = MCP_LOCK.lock().await;
    match McpConfig::load() {
        Ok(cfg) => reply(
            StatusCode::OK,
            crate::mcp::sanitized_servers_json(&cfg.servers),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

struct AddOutcome {
    server: McpServer,
    oauth_url: Option<String>,
    sync_failed: bool,
    servers: Vec<McpServer>,
}

async fn connect_add(req: Request<Incoming>, browser_form: bool, token: &str) -> Resp {
    let body = match collect_body(req).await {
        Ok(body) => body,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let server = match crate::mcp::parse_add_request(&body) {
        Ok(server) => server,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    match save_and_sync_server(server).await {
        Ok(outcome) if browser_form => html(StatusCode::OK, connect_added_html(token, &outcome)),
        Ok(outcome) => reply(
            StatusCode::OK,
            json!({
                "ok": true,
                "server": sanitized_server_json(&outcome.server),
                "oauth_url": outcome.oauth_url,
                "servers": crate::mcp::sanitized_servers_json(&outcome.servers),
            }),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn save_and_sync_server(server: McpServer) -> Result<AddOutcome> {
    let (servers, sync) = {
        let _guard = MCP_LOCK.lock().await;
        let mut cfg = McpConfig::load()?;
        cfg.upsert(server.clone());
        cfg.save()?;
        let sync = crate::mcp::sync_to_devin_and_oauth(&server).await;
        (cfg.servers.clone(), sync)
    };
    crate::harness::reset_all_sessions().await;

    let (oauth_url, sync_failed) = match sync {
        Ok(url) => (url, false),
        Err(e) => {
            warn!(server = %server.name, error = %e, "mcp devin/oauth sync failed");
            (None, true)
        }
    };
    Ok(AddOutcome {
        server,
        oauth_url,
        sync_failed,
        servers,
    })
}

fn sanitized_server_json(server: &McpServer) -> Value {
    crate::mcp::sanitized_servers_json(std::slice::from_ref(server))
        .as_array()
        .and_then(|servers| servers.first())
        .cloned()
        .unwrap_or(Value::Null)
}

async fn connect_toggle(req: Request<Incoming>, name: &str) -> Resp {
    let body = match collect_body(req).await {
        Ok(body) => body,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let enabled = enabled_from_body(&body);
    let outcome = {
        let _guard = MCP_LOCK.lock().await;
        (|| -> Result<Option<(McpServer, Vec<McpServer>)>> {
            let mut cfg = McpConfig::load()?;
            let Some(index) = cfg.servers.iter().position(|server| server.name == name) else {
                return Ok(None);
            };
            cfg.servers[index].enabled = enabled.unwrap_or(!cfg.servers[index].enabled);
            cfg.save()?;
            Ok(Some((cfg.servers[index].clone(), cfg.servers.clone())))
        })()
    };
    let (server, servers) = match outcome {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "mcp server not found"),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    crate::harness::reset_all_sessions().await;
    reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "enabled": server.enabled,
            "server": sanitized_server_json(&server),
            "servers": crate::mcp::sanitized_servers_json(&servers),
        }),
    )
}

async fn connect_remove(name: &str) -> Resp {
    let outcome = {
        let _guard = MCP_LOCK.lock().await;
        (|| -> Result<Option<Vec<McpServer>>> {
            let mut cfg = McpConfig::load()?;
            if !cfg.remove(name) {
                return Ok(None);
            }
            cfg.save()?;
            Ok(Some(cfg.servers.clone()))
        })()
    };
    let servers = match outcome {
        Ok(Some(servers)) => servers,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "mcp server not found"),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    crate::harness::reset_all_sessions().await;
    reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "removed": name,
            "servers": crate::mcp::sanitized_servers_json(&servers),
        }),
    )
}

fn connect_added_html(token: &str, outcome: &AddOutcome) -> String {
    let name = escape_html(&outcome.server.name);
    let token = escape_html(token);
    let oauth = outcome
        .oauth_url
        .as_deref()
        .map(|url| {
            format!(
                "<p><a href=\"{}\">Open the provider authorization page</a></p>",
                escape_html(url)
            )
        })
        .unwrap_or_default();
    let sync_warning = if outcome.sync_failed {
        "<p>The server was saved, but automatic Devin synchronization failed. Toggle it or save it again after signing in.</p>"
    } else {
        ""
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>MCP server connected</title></head><body><main><h1>{name} connected</h1><p>The server was saved to Verity.</p>{oauth}{sync_warning}<p><a href=\"/connect?t={token}\">Back to MCP servers</a></p></main></body></html>"
    )
}

fn escape_html(s: &str) -> String {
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

async fn collect_body(req: Request<Incoming>) -> std::result::Result<Bytes, hyper::Error> {
    req.into_body().collect().await.map(|body| body.to_bytes())
}

fn enabled_from_body(body: &[u8]) -> Option<bool> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return match value.get("enabled") {
            Some(Value::Bool(enabled)) => Some(*enabled),
            Some(Value::String(enabled)) => parse_boolish(enabled),
            _ => None,
        };
    }
    let text = std::str::from_utf8(body).ok()?;
    text.split('&')
        .filter_map(|part| part.split_once('='))
        .rev()
        .find(|(key, _)| decode_component(key) == "enabled")
        .and_then(|(_, value)| parse_boolish(&decode_component(value)))
}

fn parse_boolish(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct QueryParams(Vec<(String, String)>);

impl QueryParams {
    fn parse(query: Option<&str>) -> Self {
        Self(
            query
                .unwrap_or_default()
                .split('&')
                .filter(|part| !part.is_empty())
                .map(|part| {
                    let (key, value) = part.split_once('=').unwrap_or((part, ""));
                    (decode_component(key), decode_component(value))
                })
                .collect(),
        )
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.as_str())
    }
}

fn decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4) | low);
                        index += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `?limit=N` — default 50, clamped to 200.
fn limit(req: &Request<Incoming>) -> i32 {
    limit_query(req.uri().query())
}

fn limit_query(query: Option<&str>) -> i32 {
    QueryParams::parse(query)
        .get("limit")
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(50)
        .clamp(1, 200)
}

/// Port of the GUI's `build_dms` (crates/verity-gui/src/main.rs): one
/// row per registered bot. The bot's user id comes from `getMe` on its
/// token; `available` means the owner's 1:1 dialog with that user
/// resolved. A bot whose account can't be identified keeps a row with a
/// negative sentinel id (`available: false`) so the roster isn't
/// silently missing one.
async fn dms(api: &Api, tg: &Tg) -> Result<Value> {
    let db = api.db.clone();
    let bots =
        tokio::task::spawn_blocking(move || -> Result<Vec<Bot>> { Store::open(&db)?.list_bots() })
            .await
            .map_err(|e| Error::Other(e.to_string()))??;

    let mut out = Vec::new();
    for b in bots {
        let mut username = b.username.clone();
        let mut user_id = None;
        // A registered bot's token always knows its own id.
        if let Ok(me) = BotApi::new(&b.token).get_me().await {
            user_id = Some(me.id);
            username = username.or(me.username);
        }
        let label = match username {
            Some(u) => format!("@{u}"),
            None => b.name.clone(),
        };
        // The 1:1 chat is one of the owner's dialogs — resolve by bare id.
        let (user_id, available) = match user_id {
            Some(id) => (id, tg.peer(&id.to_string()).await.is_ok()),
            None => (-(out.len() as i64) - 1, false),
        };
        out.push(json!({
            "user_id": user_id,
            "name": b.name,
            "label": label,
            "available": available,
        }));
    }
    Ok(json!({ "dms": out }))
}

/// 1:1 history with a bot user — `no dm` when the owner's dialog with
/// that id can't be resolved (never opened, or not a user).
async fn dm_history(tg: &Tg, user_id: i64, limit: i32) -> Resp {
    match tg.peer(&user_id.to_string()).await {
        Ok(peer) => respond(
            tg.dm_history(peer, limit)
                .await
                .map(|m| json!({ "messages": m })),
        ),
        Err(_) => fail(StatusCode::NOT_FOUND, "no dm"),
    }
}

#[derive(Deserialize)]
struct SendBody {
    /// Bot user id whose 1:1 chat gets the message.
    dm: i64,
    text: String,
}

async fn send(api: Arc<Api>, req: Request<Incoming>) -> Resp {
    let Some(tg) = api.tg.as_ref() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "mtproto unavailable");
    };
    let body = match collect_body(req).await {
        Ok(body) => body,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let SendBody { dm, text } = match serde_json::from_slice::<SendBody>(&body) {
        Ok(b) => b,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let peer = match tg.peer(&dm.to_string()).await {
        Ok(p) => p,
        Err(_) => return fail(StatusCode::NOT_FOUND, "no dm"),
    };
    respond(
        tg.send_message(peer, &text)
            .await
            .map(|_| json!({ "ok": true })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_decode_plus_percent_and_use_last_duplicate() {
        let query = QueryParams::parse(Some("t=abc+123&preset=google%20calendar&t=last&bare"));
        assert_eq!(query.get("t"), Some("last"));
        assert_eq!(query.get("preset"), Some("google calendar"));
        assert_eq!(query.get("bare"), Some(""));
        assert_eq!(query.get("missing"), None);
    }

    #[test]
    fn query_decoding_keeps_malformed_percent_literal() {
        assert_eq!(decode_component("a%2Fb"), "a/b");
        assert_eq!(decode_component("a%zz"), "a%zz");
        assert_eq!(decode_component("x+y"), "x y");
    }

    #[test]
    fn limit_query_defaults_parses_and_clamps() {
        assert_eq!(limit_query(None), 50);
        assert_eq!(limit_query(Some("limit=10")), 10);
        assert_eq!(limit_query(Some("limit=0")), 1);
        assert_eq!(limit_query(Some("limit=999")), 200);
        assert_eq!(limit_query(Some("limit=nope")), 50);
    }

    #[test]
    fn bearer_auth_accepts_scheme_case_and_rejects_wrong_or_missing_token() {
        let mut headers = HeaderMap::new();
        assert!(!bearer_authorized(Some("token"), &headers));
        headers.insert(AUTHORIZATION, "Bearer token".parse().unwrap());
        assert!(bearer_authorized(Some("token"), &headers));
        headers.insert(AUTHORIZATION, "bearer token".parse().unwrap());
        assert!(bearer_authorized(Some("token"), &headers));
        headers.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!bearer_authorized(Some("token"), &headers));
        assert!(!bearer_authorized(None, &headers));
        assert!(!bearer_authorized(Some(""), &headers));
    }

    #[test]
    fn webhook_secret_header_is_exact_secret_carrier() {
        let mut headers = HeaderMap::new();
        assert_eq!(webhook_secret_header(&headers), None);
        headers.insert("x-webhook-secret", "s3cr3t".parse().unwrap());
        assert_eq!(webhook_secret_header(&headers), Some("s3cr3t"));
    }

    #[test]
    fn enabled_body_accepts_json_form_and_absent_toggle() {
        assert_eq!(enabled_from_body(br#"{"enabled":false}"#), Some(false));
        assert_eq!(enabled_from_body(br#"{"enabled":"true"}"#), Some(true));
        assert_eq!(enabled_from_body(b"enabled=0"), Some(false));
        assert_eq!(enabled_from_body(b"x=1&enabled=on"), Some(true));
        assert_eq!(enabled_from_body(b""), None);
        assert_eq!(enabled_from_body(b"enabled=maybe"), None);
    }

    #[test]
    fn api_can_be_constructed_without_mtproto_for_webhook_and_connect_routes() {
        let api = Api {
            tg: None,
            db: PathBuf::from("state.sqlite"),
            token: Some("token".into()),
            webhook_secret: None,
            webhook_tx: None,
            connect_tokens: crate::mcp::ConnectTokens::default(),
        };
        assert!(api.tg.is_none());
        assert!(api.webhook_tx.is_none());
    }
}

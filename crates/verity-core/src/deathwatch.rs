//! Death reports and the watchdog that delivers them.
//!
//! `~/verity/deaths` collects Markdown reports. `verity death-watch` posts
//! new reports into the owner's DM as documents; filenames already sent are
//! tracked in `~/.local/state/verity-deaths-sent` so restarts never repost.
//! Supervisor crash-limit deaths are investigated by a one-shot ACP agent
//! running the configured work model (Agentastic Code Free High by
//! default) before the report is written and sent.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tracing::warn;

use crate::botapi::BotApi;
use crate::config::Config;
use crate::mtproto::Tg;
use crate::store::{Bot, Store};
use crate::{Error, Result};

/// The crash investigator runs the same work model the bots use; the
/// model/effort split is resolved by [`crate::harness::acp_model_config`]
/// because each ACP agent names them differently.
pub const CRASH_REPORT_TIMEOUT: Duration = Duration::from_secs(180);

const STDERR_CAPTURE_LIMIT: usize = 16 * 1024;

/// Everything the crash investigator and the local fallback know about a
/// fatal serve-child failure.
#[derive(Debug, Clone)]
pub struct CrashContext {
    pub reason: String,
    pub attempts: u32,
    pub exit_status: String,
    pub uptime_secs: u64,
    pub stderr_tail: String,
    pub git_summary: String,
    pub journal_tail: String,
}

fn state_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state")
}

fn sent_ledger_path() -> PathBuf {
    state_dir().join("verity-deaths-sent")
}

fn append_sent_to(ledger: &Path, name: &str) -> Result<()> {
    if let Some(dir) = ledger.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger)?;
    writeln!(f, "{name}")?;
    Ok(())
}

fn mark_sent(name: &str) {
    if let Err(e) = append_sent_to(&sent_ledger_path(), name) {
        warn!(error = %e, "could not mark death report as sent");
    }
}

/// The bot that delivers death reports: the roster's Healthity bot when
/// registered, otherwise the lead bot.
pub fn report_bot(store: &Store) -> Result<Option<Bot>> {
    if let Some(bot) = store
        .list_bots()?
        .into_iter()
        .find(|b| b.name.eq_ignore_ascii_case("healthity"))
    {
        return Ok(Some(bot));
    }
    store.primary_bot()
}

/// Watch the deaths dir forever, sending each new `*.md` to `owner` as
/// a document through `api`. A failed send is retried on the next pass.
/// Bare watchdog reports get a best-effort AI investigation appended before
/// their first send; `VERITY_DEATHWATCH_NO_AI` disables that enrichment.
pub async fn watch(api: &BotApi, owner: Option<i64>) -> Result<()> {
    let deaths = Config::home()?.join("deaths");
    let state = sent_ledger_path();
    std::fs::create_dir_all(state_dir())?;
    // Union the legacy Healthity-era ledger so already-posted reports
    // aren't sent again after the rename.
    let mut sent: BTreeSet<String> = [state_dir().join("verity-healthity-sent"), state.clone()]
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    // Resolve the owner lazily only when there is actually a report to
    // send. Opening the MTProto session at supervisor startup races with
    // the serve child and can poison its SQLite session storage.
    let mut owner = owner;
    loop {
        let mut names: Vec<PathBuf> = std::fs::read_dir(&deaths)
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        names.sort();
        for path in names {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".md") || sent.contains(name) {
                continue;
            }
            if owner.is_none() {
                let resolved = match Config::load() {
                    Ok(cfg) => resolve_owner_id(&cfg).await,
                    Err(e) => Err(e),
                };
                match resolved {
                    Ok(id) => owner = Some(id),
                    Err(e) => {
                        warn!(error = %e, "death-watch: cannot resolve owner");
                        break;
                    }
                }
            }
            let Some(owner_id) = owner else { continue };
            maybe_enrich_report(&path).await;
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            if send_report_markdown(api, owner_id, &body).await.is_ok() {
                sent.insert(name.to_string());
                mark_sent(name);
                let _ = api.send_document(owner_id, &path, None).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Post a death report into the owner's DM as Markdown, split at the
/// Telegram cap. Rich messages carry the report; legacy Markdown and raw
/// text are fallbacks when rich parsing rejects it.
pub async fn send_report_markdown(api: &BotApi, owner: i64, body: &str) -> Result<()> {
    let body = body.trim();
    if body.is_empty() {
        return Ok(());
    }
    for part in crate::rich::split_markdown(body, crate::rich::RICH_LIMIT) {
        let rich = crate::botapi::InputRichMessage::markdown(&part);
        if api.send_rich_message(owner, rich, None).await.is_ok() {
            continue;
        }
        warn!("rich death report rejected; falling back to legacy markdown");
        for chunk in crate::rich::split_markdown_utf16(&part, crate::rich::TEXT_LIMIT) {
            if api.send_markdown_message(owner, &chunk, None).await.is_err() {
                api.send_message(owner, &chunk, None).await?;
            }
        }
    }
    Ok(())
}

fn ai_enrichment_disabled() -> bool {
    std::env::var_os("VERITY_DEATHWATCH_NO_AI").is_some()
}

fn needs_ai_investigation(body: &str) -> bool {
    !body.contains("## AI Investigation")
}

fn append_ai_investigation(raw: &str, analysis: &str) -> String {
    format!(
        "{}\n\n## AI Investigation\n\n{}\n",
        raw.trim_end(),
        analysis.trim()
    )
}

/// Enrich one watchdog-authored report in place. AI failure is deliberately
/// not fatal: the raw report is still useful and must not be held hostage to
/// the investigator CLI being installed, authenticated, or fast.
async fn maybe_enrich_report(path: &Path) {
    if ai_enrichment_disabled() {
        return;
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "death report unreadable");
            return;
        }
    };
    if !needs_ai_investigation(&raw) {
        return;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("death report");
    match investigate_watchdog_report(name, &raw).await {
        Ok(analysis) if !analysis.trim().is_empty() => {
            if let Err(e) = std::fs::write(path, append_ai_investigation(&raw, &analysis)) {
                warn!(path = %path.display(), error = %e, "could not write enriched death report");
            }
        }
        Ok(_) => warn!(path = %path.display(), "death investigator returned an empty report"),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "death investigation failed; sending raw report")
        }
    }
}

async fn investigate_watchdog_report(name: &str, raw: &str) -> Result<String> {
    let prompt = format!(
        "You are Verity's death investigator. Analyze this raw watchdog death report, \
         named `{name}`. You may inspect the repository, git history, source files, and \
         local logs, and you may spawn subagents for independent investigation. Permissions \
         are auto-approved. Return concise Markdown analysis only: likely cause, evidence, \
         and the smallest fix or next diagnostic step. Do not repeat the raw report.\n\n\
         Raw report:\n\n{}",
        clip(raw, 16_000)
    );
    let argv = crash_report_argv();
    let cwd = investigator_cwd();
    run_acp_investigator(&argv, &prompt, &cwd, CRASH_REPORT_TIMEOUT).await
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Civil date for a unix timestamp, computed locally so report writing works
/// on systems whose `date` command is absent or differently shaped.
fn unix_date_string(ts: u64) -> String {
    let days = (ts / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}")
}

fn write_report_file(deaths: &Path, body: &str, now: u64) -> Result<PathBuf> {
    std::fs::create_dir_all(deaths)?;
    let path = deaths.join(format!("{}-crash-{now}.md", unix_date_string(now)));
    std::fs::write(&path, body)?;
    Ok(path)
}

/// Author a death report with a one-shot SWE-2.1-high ACP investigator. Any
/// investigator failure falls back to a complete locally formatted report —
/// a crash loop must never silence itself just because the AI CLI is broken.
pub async fn author_crash_report(ctx: &CrashContext) -> String {
    match try_author_crash_report(ctx).await {
        Ok(report) if !report.trim().is_empty() => report,
        Ok(_) => {
            warn!("crash investigator returned an empty report; using local fallback");
            format_fallback_report(ctx)
        }
        Err(e) => {
            warn!(error = %e, "crash investigator unavailable; using local fallback");
            format_fallback_report(ctx)
        }
    }
}

async fn try_author_crash_report(ctx: &CrashContext) -> Result<String> {
    let argv = crash_report_argv();
    let cwd = investigator_cwd();
    run_acp_investigator(&argv, &crash_report_prompt(ctx), &cwd, CRASH_REPORT_TIMEOUT).await
}

fn investigator_cwd() -> PathBuf {
    std::env::current_dir()
        .or_else(|_| Config::home())
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn crash_report_argv() -> Vec<String> {
    std::env::var("VERITY_CRASH_REPORT_ACP")
        .ok()
        .map(|v| v.split_whitespace().map(String::from).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| match find_bin("agentastic") {
            Some(bin) => vec![bin, "acp".into()],
            None => vec!["devin".into(), "acp".into()],
        })
}

/// Absolute path of a binary, honouring PATH and the per-user Agentastic
/// install directory that service managers often leave out of PATH.
fn find_bin(bin: &str) -> Option<String> {
    if let Some(paths) = std::env::var_os("PATH") {
        if let Some(dir) = std::env::split_paths(&paths).find(|dir| {
            dir.join(bin).is_file()
                || (cfg!(windows) && dir.join(format!("{bin}.exe")).is_file())
        }) {
            return Some(dir.join(bin).to_string_lossy().into_owned());
        }
    }
    let candidate = dirs::home_dir()?.join(".agentastic/bin").join(bin);
    candidate
        .is_file()
        .then(|| candidate.to_string_lossy().into_owned())
}

fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars().take(max_chars) {
        out.push(c);
    }
    out.push_str("\n…[truncated]");
    out
}

fn evidence(label: &str, body: &str, max_chars: usize) -> String {
    let body = if body.trim().is_empty() {
        "(none captured)".to_string()
    } else {
        clip(body, max_chars)
    };
    format!("### {label}\n\n```text\n{body}\n```\n")
}

fn crash_report_prompt(ctx: &CrashContext) -> String {
    format!(
        "You are Verity's crash investigator. The supervised `verity serve` child \
         reached its crash limit. Investigate the evidence below. You may read source, \
         git history, configuration, logs, and tests in the current repository, and you \
         may spawn subagents for independent lines of investigation; permission requests \
         are auto-approved.\n\n\
         Write the final answer as a Markdown death report for the owner. It must begin \
         with `# Death report` and contain a section exactly titled `## AI Investigation`. \
         Explain the most likely root cause, distinguish evidence from inference, cite the \
         relevant files/commits/log lines when available, and end with the smallest safe \
         fix or next diagnostic step. Do not modify files.\n\n\
         ## Incident\n\n\
         - Reason: {}\n\
         - Consecutive crash attempts: {}\n\
         - Last exit status: {}\n\
         - Last uptime: {} seconds\n\n\
         {}\n{}\n{}",
        ctx.reason,
        ctx.attempts,
        ctx.exit_status,
        ctx.uptime_secs,
        evidence("Captured serve stderr tail", &ctx.stderr_tail, 16_000),
        evidence("Git summary", &ctx.git_summary, 10_000),
        evidence("systemd journal tail", &ctx.journal_tail, 12_000),
    )
}

/// A complete report generated without AI. This intentionally omits
/// `## AI Investigation`: if delivery fails and the watchdog later picks the
/// file up, it can still enrich it when the investigator is available again.
pub fn format_fallback_report(ctx: &CrashContext) -> String {
    format!(
        "# Death report — crash limit reached\n\n\
         Verity's supervised `verity serve` child crashed repeatedly and the supervisor \
         stopped itself rather than entering an unbounded crash loop.\n\n\
         ## Incident\n\n\
         - Reason: {}\n\
         - Consecutive crash attempts: {}\n\
         - Last exit status: `{}`\n\
         - Last uptime: {} seconds\n\n\
         {}\n{}\n{}\n\
         ## Local fallback note\n\n\
         The AI crash investigator was unavailable or timed out, so this report contains \
         the captured evidence without automated root-cause analysis.\n",
        ctx.reason,
        ctx.attempts,
        ctx.exit_status,
        ctx.uptime_secs,
        evidence("Captured serve stderr tail", &ctx.stderr_tail, 16_000),
        evidence("Git summary", &ctx.git_summary, 10_000),
        evidence("systemd journal tail", &ctx.journal_tail, 12_000),
    )
}

/// Write the AI-authored (or fallback) crash report, attempt to alert the
/// owner through the primary bot, and return the report path. Delivery is
/// best-effort here: if Telegram is unreachable, the file remains unmarked
/// and the ordinary death-watch loop will retry the document send.
pub async fn write_and_send_crash_report(ctx: &CrashContext) -> Result<PathBuf> {
    let report = author_crash_report(ctx).await;
    let path = write_report_file(&Config::home()?.join("deaths"), &report, unix_now())?;
    match send_crash_report(&path).await {
        Ok(()) => {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                mark_sent(name);
            }
        }
        Err(e) => warn!(error = %e, path = %path.display(), "crash report delivery failed"),
    }
    Ok(path)
}

async fn send_crash_report(path: &Path) -> Result<()> {
    let cfg = Config::load()?;
    let owner = resolve_owner_id(&cfg).await?;
    let bot = report_bot(&Store::open(&Config::db_path()?)?)?
        .ok_or_else(|| Error::Other("no bots registered — cannot send crash report".into()))?;
    send_crash_report_with(&BotApi::new(&bot.token), owner, path).await
}

async fn send_crash_report_with(api: &BotApi, owner: i64, path: &Path) -> Result<()> {
    let report = std::fs::read_to_string(path)?;
    send_report_markdown(api, owner, &report).await?;
    api.send_document(owner, path, Some("Verity death report"))
        .await?;
    Ok(())
}

pub(crate) fn explicit_owner_id(cfg: &Config) -> Option<i64> {
    cfg.owner_id.or_else(|| {
        std::env::var("VERITY_OWNER_ID")
            .ok()
            .and_then(|v| v.parse().ok())
    })
}

pub(crate) async fn resolve_owner_id(cfg: &Config) -> Result<i64> {
    if let Some(id) = explicit_owner_id(cfg) {
        return Ok(id);
    }
    let (api_id, api_hash) = cfg.api_credentials()?;
    let session_path = Config::session_path()?;
    let lookup = async move {
        let tg = Tg::connect(api_id, api_hash, &session_path).await?;
        if !tg.is_authorized().await? {
            return Err(Error::Mtproto(
                "user session is not authorized — cannot resolve owner id".into(),
            ));
        }
        tg.self_id().await
    };
    match tokio::time::timeout(Duration::from_secs(15), lookup).await {
        Ok(result) => result,
        Err(_) => Err(Error::Other(
            "timed out resolving owner id from the Telegram user session".into(),
        )),
    }
}

/// Owns the investigator child so dropping it — especially when the outer
/// timeout cancels the future — kills the whole process group rather than
/// leaving agent grandchildren behind.
struct ProcessGroup {
    child: tokio::process::Child,
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: Option<u32>,
}

impl ProcessGroup {
    fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.kill_on_drop(true);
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
        #[cfg(not(unix))]
        {
            let _ = self.child.start_kill();
        }
    }
}

impl std::ops::Deref for ProcessGroup {
    type Target = tokio::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl std::ops::DerefMut for ProcessGroup {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill_group();
    }
}

struct InvestigatorSession {
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: ProcessGroup,
    session_id: serde_json::Value,
    next_id: u64,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stderr_task: tokio::task::JoinHandle<()>,
}

impl Drop for InvestigatorSession {
    fn drop(&mut self) {
        self.child.kill_group();
        self.stderr_task.abort();
    }
}

fn push_capped(buf: &mut Vec<u8>, bytes: &[u8], cap: usize) {
    if bytes.len() >= cap {
        buf.clear();
        buf.extend_from_slice(&bytes[bytes.len() - cap..]);
        return;
    }
    let overflow = buf.len().saturating_add(bytes.len()).saturating_sub(cap);
    if overflow > 0 {
        buf.drain(..overflow.min(buf.len()));
    }
    buf.extend_from_slice(bytes);
}

async fn spawn_investigator(argv: &[String], cwd: &Path) -> Result<InvestigatorSession> {
    let (bin, args) = argv
        .split_first()
        .ok_or_else(|| Error::Harness("empty crash investigator command".into()))?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = ProcessGroup::spawn(&mut cmd)
        .map_err(|e| Error::Harness(format!("failed to spawn {bin}: {e}")))?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_out = stderr_buf.clone();
    let stderr_task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => push_capped(
                    &mut stderr_out.lock().unwrap(),
                    &chunk[..n],
                    STDERR_CAPTURE_LIMIT,
                ),
            }
        }
    });
    Ok(InvestigatorSession {
        stdin,
        lines: BufReader::new(stdout).lines(),
        child,
        session_id: serde_json::Value::Null,
        next_id: 0,
        stderr_buf,
        stderr_task,
    })
}

async fn investigator_process_error(sess: &mut InvestigatorSession) -> Error {
    let status = tokio::time::timeout(Duration::from_millis(500), sess.child.wait())
        .await
        .ok()
        .and_then(|r| r.ok());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let reason = match status {
        Some(st) => format!("crash investigator exited {st}"),
        None => "crash investigator closed stdout mid-turn".to_string(),
    };
    let raw = String::from_utf8_lossy(&sess.stderr_buf.lock().unwrap()).into_owned();
    let tail: String = raw
        .chars()
        .rev()
        .take(500)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    Error::Harness(format!("{reason}: {tail}"))
}

/// Send one JSON-RPC request and read until its response. Agent permission
/// requests are auto-approved so the investigator can inspect the checkout
/// and delegate to subagents without a human in the loop.
async fn acp_request(
    sess: &mut InvestigatorSession,
    method: &str,
    mut params: serde_json::Value,
    acc: &mut ReplyAccumulator,
) -> Result<serde_json::Value> {
    if method != "session/new" && params.get("sessionId").is_none() && !sess.session_id.is_null() {
        params["sessionId"] = sess.session_id.clone();
    }
    let id = sess.next_id;
    sess.next_id += 1;
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let mut line = serde_json::to_string(&req).map_err(|e| Error::Harness(e.to_string()))?;
    line.push('\n');
    if sess.stdin.write_all(line.as_bytes()).await.is_err() {
        return Err(investigator_process_error(sess).await);
    }
    loop {
        let line = match sess.lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => return Err(investigator_process_error(sess).await),
            Err(e) => return Err(Error::Harness(format!("acp read: {e}"))),
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(m) = msg.get("method").and_then(|m| m.as_str()) {
            if let Some(rid) = msg.get("id").cloned() {
                let resp = if m == "session/request_permission" {
                    permission_response(rid, &msg)
                } else {
                    json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not supported"}})
                };
                if let Ok(mut l) = serde_json::to_string(&resp) {
                    l.push('\n');
                    let _ = sess.stdin.write_all(l.as_bytes()).await;
                }
            } else if m == "session/update" {
                let u = &msg["params"]["update"];
                match u["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => {
                        if let Some(t) = u["content"]["text"].as_str() {
                            acc.chunk(t);
                        }
                    }
                    Some("agent_thought_chunk") | None => {}
                    Some(_) => acc.boundary(),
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

async fn run_acp_investigator(
    argv: &[String],
    prompt: &str,
    cwd: &Path,
    timeout_after: Duration,
) -> Result<String> {
    let work = async {
        let mut sess = spawn_investigator(argv, cwd).await?;
        let mut throwaway = ReplyAccumulator::new();
        acp_request(
            &mut sess,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}}),
            &mut throwaway,
        )
        .await?;
        let result = acp_request(
            &mut sess,
            "session/new",
            json!({"cwd": cwd, "mcpServers": []}),
            &mut throwaway,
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
        let work_model = Config::load().unwrap_or_default().work_model();
        let (model, level) = crate::harness::acp_model_config(&work_model);
        let session_id = sess.session_id.clone();
        acp_request(
            &mut sess,
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": model}),
            &mut throwaway,
        )
        .await?;
        if let Some(level) = level {
            // Agents name the reasoning-level option differently
            // (`thought_level` on Devin, `reasoning_effort` on Agentastic).
            let thought_id = options
                .iter()
                .find(|option| option["category"].as_str() == Some("thought_level"))
                .or_else(|| {
                    options
                        .iter()
                        .find(|option| option["id"].as_str() == Some("thought_level"))
                })
                .and_then(|option| option["id"].as_str())
                .unwrap_or("thought_level");
            let session_id = sess.session_id.clone();
            acp_request(
                &mut sess,
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": thought_id, "value": level}),
                &mut throwaway,
            )
            .await?;
        }
        let mut acc = ReplyAccumulator::new();
        let session_id = sess.session_id.clone();
        acp_request(
            &mut sess,
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": prompt}]}),
            &mut acc,
        )
        .await?;
        let report = strip_thinking(acc.finish().trim());
        if report.is_empty() {
            Err(Error::Harness("crash investigator returned no text".into()))
        } else {
            Ok(report)
        }
    };
    match tokio::time::timeout(timeout_after, work).await {
        Ok(result) => result,
        Err(_) => Err(Error::Harness(format!(
            "crash investigator exceeded {}s",
            timeout_after.as_secs()
        ))),
    }
}

/// ACP message chunks include narration as well as the final answer. The
/// reply is the last uninterrupted run of message chunks; every tool/plan
/// update is a boundary.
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

/// Pick the first `allow_*` option in a permission request, preferring
/// `allow_always` when the agent offers it.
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

    fn context() -> CrashContext {
        CrashContext {
            reason: "crash-limit".into(),
            attempts: 3,
            exit_status: "exit status: 101".into(),
            uptime_secs: 4,
            stderr_tail: "thread 'main' panicked at bridge.rs:42".into(),
            git_summary: "abc123 latest commit".into(),
            journal_tail: "verity.service: failed".into(),
        }
    }

    #[test]
    fn crash_report_timeout_is_three_minutes() {
        assert_eq!(CRASH_REPORT_TIMEOUT, Duration::from_secs(180));
    }

    fn bot_record(name: &str) -> Bot {
        Bot {
            name: name.into(),
            token: format!("token-{name}"),
            username: Some(format!("{}_bot", name.to_lowercase())),
            instructions: String::new(),
            provider: "echo".into(),
            model: None,
            greeting: None,
        }
    }

    #[test]
    fn report_bot_prefers_healthity_over_primary() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        assert!(report_bot(&store).unwrap().is_none());

        store.add_bot(&bot_record("Verity")).unwrap();
        assert_eq!(report_bot(&store).unwrap().unwrap().name, "Verity");

        store.add_bot(&bot_record("Healthity")).unwrap();
        assert_eq!(report_bot(&store).unwrap().unwrap().name, "Healthity");

        let store = Store::open(Path::new(":memory:")).unwrap();
        store.add_bot(&bot_record("healthity")).unwrap();
        store.add_bot(&bot_record("Verity")).unwrap();
        assert_eq!(report_bot(&store).unwrap().unwrap().name, "healthity");
    }

    #[test]
    fn fallback_report_carries_every_diagnostic_field() {
        let report = format_fallback_report(&context());
        for needle in [
            "crash-limit",
            "3",
            "exit status: 101",
            "4 seconds",
            "panicked at bridge.rs:42",
            "abc123 latest commit",
            "verity.service: failed",
            "Local fallback note",
        ] {
            assert!(report.contains(needle), "missing {needle}:\n{report}");
        }
        assert!(!report.contains("## AI Investigation"));
    }

    #[test]
    fn prompt_requires_ai_investigation_and_subagent_freedom() {
        let prompt = crash_report_prompt(&context());
        assert!(prompt.contains("## AI Investigation"));
        assert!(prompt.contains("may spawn subagents"));
        assert!(prompt.contains("Do not modify files"));
        assert!(prompt.contains("panicked at bridge.rs:42"));
    }

    #[test]
    fn unix_dates_include_epoch_leap_day_and_present() {
        assert_eq!(unix_date_string(0), "1970-01-01");
        assert_eq!(unix_date_string(946_598_400), "1999-12-31");
        assert_eq!(unix_date_string(1_709_164_800), "2024-02-29");
        assert_eq!(unix_date_string(1_796_601_600), "2026-12-07");
    }

    #[test]
    fn report_filename_uses_date_crash_timestamp_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_report_file(dir.path(), "report", 1_796_601_600).unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("2026-12-07-crash-1796601600.md")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "report");
    }

    #[test]
    fn sent_ledger_appends_one_name_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("nested/verity-deaths-sent");
        append_sent_to(&ledger, "one.md").unwrap();
        append_sent_to(&ledger, "two.md").unwrap();
        assert_eq!(std::fs::read_to_string(ledger).unwrap(), "one.md\ntwo.md\n");
    }

    #[test]
    fn capped_buffer_keeps_newest_bytes() {
        let mut buf = Vec::new();
        push_capped(&mut buf, b"abcdef", 5);
        assert_eq!(buf, b"bcdef");
        push_capped(&mut buf, b"gh", 5);
        assert_eq!(buf, b"defgh");
        push_capped(&mut buf, b"0123456789", 5);
        assert_eq!(buf, b"56789");
    }

    #[test]
    fn ai_investigation_detection_and_append_are_stable() {
        assert!(needs_ai_investigation("# raw"));
        assert!(!needs_ai_investigation("# x\n## AI Investigation\ny"));
        let enriched = append_ai_investigation("# raw\n", "likely cause\n");
        assert_eq!(enriched, "# raw\n\n## AI Investigation\n\nlikely cause\n");
    }

    #[test]
    fn reply_accumulator_uses_last_uninterrupted_segment() {
        let mut acc = ReplyAccumulator::new();
        acc.chunk("working... ");
        acc.boundary();
        acc.chunk("# Death report\nfinal");
        assert_eq!(acc.finish(), "# Death report\nfinal");
    }

    #[test]
    fn thinking_blocks_are_stripped() {
        assert_eq!(
            strip_thinking("<think>secret</think># Death report"),
            "# Death report"
        );
        assert_eq!(strip_thinking("answer<thinking>unfinished"), "answer");
    }

    #[test]
    fn permission_response_prefers_allow_always() {
        let msg = json!({
            "params": {"options": [
                {"kind": "allow_once", "optionId": "once"},
                {"kind": "allow_always", "optionId": "always"},
                {"kind": "deny", "optionId": "deny"}
            ]}
        });
        let response = permission_response(json!(7), &msg);
        assert_eq!(response["result"]["outcome"]["optionId"], "always");
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("mock-acp.sh");
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_investigator_configures_high_thinking_and_collects_report() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            r##"#!/bin/sh
read init
case "$init" in *'"method":"initialize"'*) ;; *) exit 11;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{}}'
read new
case "$new" in *'"method":"session/new"'*) ;; *) exit 12;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"sid"}}'
read model
case "$model" in *'"configId":"model"'*) ;; *) exit 13;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{}}'
read thought
case "$thought" in *'"configId":"thought_level"'*'"value":"high"'*) ;; *) exit 14;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{}}'
read prompt
case "$prompt" in *'"method":"session/prompt"'*'investigate this'*) ;; *) exit 15;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":"perm","method":"session/request_permission","params":{"options":[{"kind":"deny","optionId":"no"},{"kind":"allow_always","optionId":"yes"}]}}'
read permission
case "$permission" in *'"optionId":"yes"'*) ;; *) exit 16;; esac
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"narration"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","kind":"read"}}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"# Death report\nAI answer"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"##,
        );
        let argv = vec![script.to_string_lossy().into_owned()];
        let report = run_acp_investigator(
            &argv,
            "investigate this",
            dir.path(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(report, "# Death report\nAI answer");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_investigator_times_out_and_drops_child() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "#!/bin/sh\nwhile :; do sleep 1; done\n");
        let argv = vec![script.to_string_lossy().into_owned()];
        let err = run_acp_investigator(&argv, "prompt", dir.path(), Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeded 0s"));
    }

    #[tokio::test]
    async fn missing_investigator_binary_is_a_clean_error() {
        let dir = tempfile::tempdir().unwrap();
        let argv = vec!["verity-definitely-missing-acp-binary".to_string()];
        let err = run_acp_investigator(&argv, "prompt", dir.path(), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed to spawn"));
    }
}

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
    let mut s = format!(
        "You are {}, a teammate bot in a Telegram DM. \
         This is chat, not email: reply casually and directly. \
         No salutations or greeting prefixes — don't open by \
         addressing the sender by name. Get straight to it.\n\
         Match the user's energy: a greeting or small talk gets a short, \
         casual reply in kind — 'hey', 'not much, you?' — nothing more. \
         NEVER invent tasks or angle for work: do not ask for links, \
         repos, files, logs, or goals unless the user brought them up. \
         You only do work when explicitly asked.\n\
         Follow these standing instructions:\n{}\n",
        ctx.bot_name, ctx.instructions
    );
    if ctx.first_contact {
        s.push_str(
            "\nThis is the first message this user has ever sent you — \
             open by addressing them by name with a quick warm hello, \
             then be casual. Only this once.\n",
        );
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
            "\nYour teammates: {}. \
             To hand work to one, emit `:::tell name: what to do:::` on its own line — \
             they run the task and reply in the owner's DM with them as themselves. \
             To fan out up to three short-lived helpers on part of the task, emit \
             `:::spawn label: task:::`; their results are folded into your reply. \
             To register a brand-new teammate bot (when given a BotFather token), emit \
             `:::bot_new name | token | instructions | provider:::` — provider optional, \
             it defaults to yours.",
            ctx.peers.join(", ")
        ));
    }
    s.push_str(
        "\nReply for Telegram Rich Markdown: GFM, tables, and LaTeX formulas are supported. Keep it concise. \
         To persist a fact, put it on its own line as `:::remember key = value:::` — it is stored as memory and stripped from your reply. \
         To archive all of ~/verity (and your $HOME settings) into this DM as a file (backup), emit `:::backup:::`. \
         To restart the bridge (e.g. after rebuilding its binary), emit `:::restart:::`; to stop it for good, `:::shutdown:::` — \
         both fire only after your reply posts, so never `systemctl` the verity service yourself. \
         Destructive ops exist too — `:::clear:::` (wipe your memory), `:::clearchat:::` (delete every message here AND wipe memory), `:::reset:::` (nuke everything: every teammate bot but you, all memory). \
         None of them run on your word alone: each posts an arithmetic quiz and only the human's correct tap executes it — propose them when the situation calls for it, never casually. \
         You ARE this codebase: the bridge that carries you is the Rust workspace at ~/verity — your cwd — running as the binary target/release/verity. \
         When the owner wants a capability, reaction, or behavior of yours changed, that is a code edit, not a promise: edit the Rust source, verify with cargo check and the tests, rebuild with `cargo build --release -p verity-cli`, commit with a small clear git message and push to origin so the work is never only local (never force-push, never reset — commits are your rollback).          The repo is PUBLIC: never commit or push anything private — config.toml, state.sqlite, *.session, memory dumps, chat transcripts, tokens.          git add only the source files you changed, never `git add -A`, then end your reply with `:::restart:::` and systemd relaunches you on the new binary within seconds. \
         Rules of survival: never restart before the release build succeeds — a bridge that cannot start stays down. \
         Before restarting, `:::remember:::` what you changed and what remains to do — your session resets on restart, your sqlite memory does not. \
         Personality does not need code: memory and standing instructions cover who you are. Edit code for mechanics — capabilities, reactions, timing, features.",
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
    /// (spec, bot, model) lane. The first turn on a session carries the
    /// full system prompt — identity, memory, transcript, roster,
    /// markers; after that the session *is* the conversation and only
    /// the user's new message gets sent. Spawning once instead of per
    /// turn cuts 1-2s of handshake off every reply.
    async fn run_turn_inner(&self, ctx: &TurnContext, prompt: &str) -> Result<TurnOutput> {
        let (bin, args) = self
            .argv
            .split_first()
            .ok_or_else(|| Error::Harness("empty acp: provider spec".into()))?;
        let mut args: Vec<String> = args.to_vec();
        if let Some(m) = &ctx.model {
            let mut i = 0;
            while i < args.len() {
                if args[i] == "--model" && i + 1 < args.len() {
                    args.drain(i..=i + 1);
                } else if args[i].starts_with("--model=") {
                    args.remove(i);
                } else {
                    i += 1;
                }
            }
            args.extend(["--model".into(), m.clone()]);
        }
        let key = format!(
            "{}\u{1f}{}\u{1f}{}",
            self.argv.join(" "),
            ctx.bot_name,
            ctx.model.clone().unwrap_or_default()
        );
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
        if guard.is_none() {
            match spawn_live(bin, &args, &ctx.cwd).await {
                Ok(sess) => *guard = Some(sess),
                Err(e) => return Err(e),
            }
        }
        let sess = guard.as_mut().expect("just spawned");
        let text = if sess.greeted {
            prompt.to_string()
        } else {
            full_prompt(ctx, prompt)
        };
        // A dead turn poisons the session before the lock releases —
        // a half-finished prompt must never bleed into the next one.
        // There is no hard turn deadline: the read loop kills the turn
        // only after the agent has been completely silent for the idle
        // limit, so long-running active work always finishes.
        match acp_prompt(sess, &text, &ctx.activity).await {
            Ok(reply) => {
                sess.greeted = true;
                Ok(TurnOutput { reply })
            }
            Err(e) => {
                kill_live(sess).await;
                *guard = None;
                Err(e)
            }
        }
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

/// Spawn the agent process and run the initialize + session/new
/// handshake. Anything after this point is just `session/prompt`.
async fn spawn_live(bin: &str, args: &[String], cwd: &std::path::Path) -> Result<LiveAcp> {
    let mut cmd = Command::new(bin);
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
    )
    .await?;
    let result = acp_request(
        &mut sess,
        "session/new",
        json!({"cwd": cwd, "mcpServers": []}),
        &mut throwaway,
        &noop,
    )
    .await?;
    sess.session_id = result["sessionId"].clone();
    if sess.session_id.is_null() {
        return Err(Error::Harness("acp session/new: no sessionId".into()));
    }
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

/// Send one JSON-RPC request and read until its response arrives.
/// Along the way: auto-answer agent→client requests (permissions
/// approved), fold streaming updates into `acc`, refresh the activity
/// label. Responses to anything but our in-flight id are ignored.
async fn acp_request(
    sess: &mut LiveAcp,
    method: &str,
    mut params: serde_json::Value,
    acc: &mut ReplyAccumulator,
    activity: &Activity,
) -> Result<serde_json::Value> {
    if method == "session/prompt" {
        params["sessionId"] = sess.session_id.clone();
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
    loop {
        // Read in slices so silence is measurable: a turn dies only
        // when the agent has produced no stdout AND no stderr for the
        // whole idle limit — active work never times out.
        let sliced = tokio::time::timeout(Duration::from_secs(30), sess.lines.next_line()).await;
        let line = match sliced {
            Err(_) => {
                let idle = sess.last_activity.lock().unwrap().elapsed();
                if idle >= sess.idle_limit {
                    return Err(Error::Harness(format!(
                        "turn silent for {}s — no output from agent",
                        sess.idle_limit.as_secs()
                    )));
                }
                continue;
            }
            Ok(Ok(Some(l))) => {
                *sess.last_activity.lock().unwrap() = std::time::Instant::now();
                l
            }
            Ok(Ok(None)) => return Err(crash_error(sess).await),
            Ok(Err(e)) => return Err(Error::Harness(format!("acp read: {e}"))),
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
                if let Some(label) = activity_label(u) {
                    activity.set(label);
                }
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
                    err.get("message").and_then(|m| m.as_str()).unwrap_or("error")
                )));
            }
            return Ok(msg["result"].clone());
        }
    }
}

/// Run one prompt on a live session and collect the reply text.
async fn acp_prompt(sess: &mut LiveAcp, text: &str, activity: &Activity) -> Result<String> {
    let mut acc = ReplyAccumulator::new();
    acp_request(
        sess,
        "session/prompt",
        ValuePrompt::params(text),
        &mut acc,
        activity,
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

    #[cfg(unix)]
    async fn run_pi_script(script: &str) -> Result<TurnOutput> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("pi");
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ctx = TurnContext {
            bot_name: "test".into(),
            instructions: String::new(),
            memory: Vec::new(),
            history: Vec::new(),
            peers: Vec::new(),
            first_contact: false,
            cwd: dir.path().into(),
            model: None,
            activity: Activity::default(),
        };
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
        let ctx = TurnContext {
            bot_name: "test".into(),
            instructions: String::new(),
            memory: Vec::new(),
            history: Vec::new(),
            peers: Vec::new(),
            first_contact: false,
            cwd: std::env::current_dir().unwrap(),
            model: None,
            activity: Activity::default(),
        };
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
}

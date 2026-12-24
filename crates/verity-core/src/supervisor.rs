//! Portable process supervision for `verity serve` — no systemd required.
//!
//! The supervisor owns one child running `verity serve`, restarts it after
//! crashes or `:::restart:::`, honors the asleep flag written by
//! `:::shutdown:::`, kills wedged children when their heartbeat stops, and
//! notices restart requests left by `verity self-update`. It is deliberately
//! small: operating-system autostart can still be supplied by systemd,
//! launchd, Task Scheduler, tmux, or any other launcher, but the bridge's
//! liveness no longer depends on systemd semantics.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tracing::{info, warn};

use crate::botapi::BotApi;
use crate::config::Config;
use crate::store::Store;
use crate::{deathwatch, liveness, Error, Result};

const HEARTBEAT_CHECK: Duration = Duration::from_secs(10);
const RESTART_MIN: Duration = Duration::from_secs(1);
const RESTART_MAX: Duration = Duration::from_secs(60);
const STABLE_AFTER: Duration = Duration::from_secs(60);
const STDERR_CAPTURE_LIMIT: usize = 16 * 1024;

/// Unexpected short-lived serve children are retried twice; the third
/// consecutive crash is fatal to the supervisor and produces a death report.
pub const MAX_CRASH_RETRIES: u32 = 3;

/// Portable supervisor knobs. `serve_args` are appended after `serve` —
/// normally `--echo` and/or `--no-context`.
pub struct Options {
    pub serve_args: Vec<String>,
    /// Run `verity self-update` on this cadence. `None` disables it.
    pub self_update_every: Option<Duration>,
}

/// Run the serve child until Ctrl-C, `:::shutdown:::`, or the crash limit.
/// Ordinary child exits are restarted until they form a short-lived crash
/// loop; three consecutive short-lived crashes are evidence that blind
/// retries are only hiding a fatal bug.
pub async fn run(opts: Options) -> Result<()> {
    if let Some(every) = opts.self_update_every {
        spawn_self_update(every);
    }
    spawn_death_watch();

    let mut backoff = RESTART_MIN;
    let mut consecutive_crashes = 0_u32;
    loop {
        if liveness::asleep_path().exists() {
            println!("asleep flag set — supervisor staying down");
            return Ok(());
        }

        let mut spawned = spawn_serve(&opts.serve_args)?;
        let pid = spawned.child.id();
        let started = Instant::now();
        info!(pid, "serve child started");

        let mut check = tokio::time::interval(HEARTBEAT_CHECK);
        // Consume the immediate first tick; the first real check lands one
        // interval in, after the child has had time to write its first beat.
        check.tick().await;

        let mut status = None;
        let mut operator_stop = false;
        let mut intentional_recycle = false;
        loop {
            tokio::select! {
                s = spawned.child.wait() => {
                    status = Some(s?);
                    break;
                }
                _ = tokio::signal::ctrl_c() => {
                    operator_stop = true;
                    let _ = spawned.child.kill().await;
                    break;
                }
                _ = check.tick() => {
                    if liveness::take_restart_request() {
                        info!("restart requested — recycling serve child");
                        intentional_recycle = true;
                        let _ = spawned.child.kill().await;
                        break;
                    }
                    if liveness::asleep_path().exists() {
                        info!("asleep flag appeared — stopping serve child");
                        intentional_recycle = true;
                        let _ = spawned.child.kill().await;
                        break;
                    }
                    if started.elapsed() > liveness::STALE_AFTER
                        && heartbeat_stale_for(pid, liveness::STALE_AFTER)
                    {
                        warn!(pid, "serve heartbeat stale — killing wedged child");
                        let _ = spawned.child.kill().await;
                        break;
                    }
                }
            }
        }

        // Reap the child when the select branch was a signal/maintenance
        // restart rather than the child's own exit.
        if status.is_none() {
            status = spawned.child.wait().await.ok();
        }
        if operator_stop {
            stop_stderr_capture(spawned.stderr_task).await;
            println!("supervisor stopping");
            return Ok(());
        }
        if liveness::asleep_path().exists() {
            stop_stderr_capture(spawned.stderr_task).await;
            println!("asleep flag set — supervisor staying down");
            return Ok(());
        }

        // Give the pipe drainer a brief grace period after process death;
        // detached grandchildren can hold the pipe open forever, so there is
        // no useful EOF to await. What is already in the ring is the tail.
        stop_stderr_capture(spawned.stderr_task).await;
        let stderr_tail = spawned.stderr_tail.string();

        let uptime = started.elapsed();
        consecutive_crashes =
            next_consecutive_crashes(consecutive_crashes, uptime, intentional_recycle);
        backoff = if intentional_recycle {
            RESTART_MIN
        } else {
            next_backoff(backoff, uptime)
        };
        let crash_limit_reached = consecutive_crashes >= MAX_CRASH_RETRIES;
        match status {
            Some(s) => {
                if crash_limit_reached {
                    warn!(status = %s, uptime_s = uptime.as_secs(), attempts = consecutive_crashes, "serve child crash limit reached")
                } else {
                    warn!(status = %s, uptime_s = uptime.as_secs(), backoff_s = backoff.as_secs(), attempts = consecutive_crashes, "serve child exited; restarting")
                }
            }
            None => {
                if crash_limit_reached {
                    warn!(
                        uptime_s = uptime.as_secs(),
                        attempts = consecutive_crashes,
                        "serve child status unknown; crash limit reached"
                    )
                } else {
                    warn!(
                        uptime_s = uptime.as_secs(),
                        backoff_s = backoff.as_secs(),
                        attempts = consecutive_crashes,
                        "serve child status unknown; restarting"
                    )
                }
            }
        }

        if crash_limit_reached {
            let ctx = collect_crash_context(
                consecutive_crashes,
                status
                    .as_ref()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                uptime,
                stderr_tail,
            )
            .await;
            if let Err(e) = deathwatch::write_and_send_crash_report(&ctx).await {
                warn!(error = %e, "could not write/send crash report");
            }
            let asleep_result = write_crash_limit_asleep();
            let mut message = format!(
                "serve child crashed {consecutive_crashes} consecutive times; supervisor stopping after death report"
            );
            if let Err(e) = asleep_result {
                message.push_str(&format!("; could not write asleep flag: {e}"));
            }
            return Err(Error::Other(message));
        }

        tokio::time::sleep(backoff).await;
    }
}

#[derive(Clone, Default)]
struct StderrTail {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl StderrTail {
    fn push_line(&self, line: &str) {
        let mut buf = self.bytes.lock().unwrap();
        push_capped(&mut buf, line.as_bytes(), STDERR_CAPTURE_LIMIT);
        push_capped(&mut buf, b"\n", STDERR_CAPTURE_LIMIT);
    }

    fn string(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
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

struct SpawnedServe {
    child: Child,
    stderr_tail: StderrTail,
    stderr_task: tokio::task::JoinHandle<()>,
}

fn spawn_serve(serve_args: &[String]) -> Result<SpawnedServe> {
    // VERITY_SERVE_BIN matters for self-updating installs: the supervisor
    // can itself be a copy outside target/, while every serve child comes
    // from the freshly rebuilt release binary. Windows especially needs
    // that split because a running executable cannot be overwritten.
    let exe = std::env::var("VERITY_SERVE_BIN")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_file())
        .map(Ok)
        .unwrap_or_else(std::env::current_exe)?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .args(serve_args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stderr_tail = StderrTail::default();
    let stderr_task = match child.stderr.take() {
        Some(stderr) => spawn_stderr_forwarder(stderr, stderr_tail.clone()),
        None => tokio::spawn(async {}),
    };
    Ok(SpawnedServe {
        child,
        stderr_tail,
        stderr_task,
    })
}

fn spawn_stderr_forwarder(stderr: ChildStderr, capture: StderrTail) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut supervisor_stderr = tokio::io::stderr();
        while let Ok(Some(line)) = lines.next_line().await {
            capture.push_line(&line);
            // Keep live logs visible in journald/the terminal exactly as
            // lines arrive. A closed supervisor stderr must not stop capture.
            let mut forwarded = line.into_bytes();
            forwarded.push(b'\n');
            let _ = supervisor_stderr.write_all(&forwarded).await;
            let _ = supervisor_stderr.flush().await;
        }
    })
}

async fn stop_stderr_capture(task: tokio::task::JoinHandle<()>) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
}

fn write_crash_limit_asleep() -> Result<()> {
    let path = liveness::asleep_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, "crash-limit\n")?;
    Ok(())
}

async fn collect_crash_context(
    attempts: u32,
    exit_status: String,
    uptime: Duration,
    stderr_tail: String,
) -> deathwatch::CrashContext {
    deathwatch::CrashContext {
        reason: "crash-limit".into(),
        attempts,
        exit_status,
        uptime_secs: uptime.as_secs(),
        stderr_tail,
        git_summary: git_summary().await,
        journal_tail: journal_tail().await,
    }
}

async fn command_output_best_effort(program: &str, args: &[&str]) -> String {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(program).args(args).output(),
    )
    .await;
    match output {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            match (stdout.is_empty(), stderr.is_empty()) {
                (false, false) => format!("{stdout}\n{stderr}"),
                (false, true) => stdout,
                (true, false) => stderr,
                (true, true) => format!("(no output; status {})", out.status),
            }
        }
        Ok(Err(e)) => format!("(unavailable: {e})"),
        Err(_) => "(unavailable: command timed out)".into(),
    }
}

async fn git_summary() -> String {
    let log = command_output_best_effort("git", &["log", "-n", "5", "--stat"]).await;
    let status = command_output_best_effort("git", &["status", "--short"]).await;
    format!("$ git log -n 5 --stat\n{log}\n\n$ git status --short\n{status}")
}

async fn journal_tail() -> String {
    command_output_best_effort(
        "journalctl",
        &["--user", "-u", "verity.service", "-n", "80", "--no-pager"],
    )
    .await
}

fn spawn_death_watch() {
    tokio::spawn(async move {
        let cfg = match Config::load() {
            Ok(cfg) => cfg,
            Err(e) => {
                warn!(error = %e, "death-watch disabled: config unavailable");
                return;
            }
        };
        // Never open the user MTProto session here: the serve child owns
        // tg.session while it runs, and concurrent sqlite access races.
        // Without an explicit owner id, watch() resolves it lazily only when
        // a death report actually needs to be sent.
        let owner = deathwatch::explicit_owner_id(&cfg);
        let store = match Config::db_path().and_then(|path| Store::open(&path)) {
            Ok(store) => store,
            Err(e) => {
                warn!(error = %e, "death-watch disabled: database unavailable");
                return;
            }
        };
        let bot = match deathwatch::report_bot(&store) {
            Ok(Some(bot)) => bot,
            Ok(None) => {
                warn!("death-watch disabled: no bots registered");
                return;
            }
            Err(e) => {
                warn!(error = %e, "death-watch disabled: bot lookup failed");
                return;
            }
        };
        info!(bot = %bot.name, "death-watch started");
        if let Err(e) = deathwatch::watch(&BotApi::new(&bot.token), owner).await {
            warn!(error = %e, "death-watch stopped");
        }
    });
}

fn spawn_self_update(every: Duration) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(every);
        // Consume the immediate tick so the first update happens one full
        // interval after boot, not during startup.
        timer.tick().await;
        loop {
            timer.tick().await;
            if liveness::asleep_path().exists() {
                continue;
            }
            info!("running periodic self-update");
            match tokio::task::spawn_blocking(crate::selfupdate::run).await {
                Ok(Ok(())) => info!("self-update pass finished"),
                Ok(Err(e)) => warn!(error = %e, "self-update failed"),
                Err(e) => warn!(error = %e, "self-update task failed"),
            }
        }
    });
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True when the heartbeat file belongs to `pid` and its newest beat is
/// older than `stale_after`. Missing or foreign files are not evidence of a
/// wedge — the child may still be booting, or the file may belong to another
/// serve instance.
fn heartbeat_stale_for(pid: Option<u32>, stale_after: Duration) -> bool {
    let body = match std::fs::read_to_string(liveness::heartbeat_path()) {
        Ok(b) => b,
        Err(_) => return false,
    };
    heartbeat_stale_body(&body, pid, unix_now(), stale_after)
}

fn heartbeat_stale_body(body: &str, pid: Option<u32>, now: u64, stale_after: Duration) -> bool {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    match (pid, json.get("pid").and_then(|p| p.as_u64())) {
        (Some(want), Some(got)) if want as u64 != got => return false,
        (Some(_), None) => return false,
        _ => {}
    }
    let newest = json
        .get("beats")
        .and_then(|b| b.as_object())
        .into_iter()
        .flat_map(|beats| beats.values())
        .filter_map(|v| v.as_u64())
        .max();
    newest.is_some_and(|ts| now.saturating_sub(ts) > stale_after.as_secs())
}

/// Crash backoff doubles up to a minute; a child that stayed up for a
/// healthy stretch resets the backoff because its next exit is a fresh
/// failure, not a restart loop.
fn next_backoff(previous: Duration, uptime: Duration) -> Duration {
    if uptime >= STABLE_AFTER {
        RESTART_MIN
    } else {
        (previous * 2).min(RESTART_MAX)
    }
}

/// Count only short-lived unexpected failures as part of a crash loop. A
/// child healthy for `STABLE_AFTER` has proven the binary can run, and an
/// intentional recycle (`:::restart:::`, self-update, operator asleep flag)
/// is not a crash at all.
fn next_consecutive_crashes(current: u32, uptime: Duration, intentional_recycle: bool) -> u32 {
    if intentional_recycle || uptime >= STABLE_AFTER {
        0
    } else {
        current.saturating_add(1)
    }
}

/// State-file path used for portable restarts. Exposed for tests and docs.
pub fn restart_request_path() -> PathBuf {
    liveness::restart_request_path()
}

/// Ask any running portable supervisor to recycle its serve child.
pub fn request_restart() -> Result<()> {
    let path = restart_request_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, b"restart")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_stale_only_for_matching_pid() {
        let body = r#"{"pid":42,"beats":{"_boot":100,"scout":100}}"#;
        assert!(heartbeat_stale_body(
            body,
            Some(42),
            200,
            Duration::from_secs(50)
        ));
        assert!(!heartbeat_stale_body(
            body,
            Some(43),
            200,
            Duration::from_secs(50)
        ));
        assert!(!heartbeat_stale_body(
            body,
            Some(42),
            149,
            Duration::from_secs(50)
        ));
    }

    #[test]
    fn heartbeat_uses_newest_beat() {
        let body = r#"{"pid":42,"beats":{"old":1,"new":190}}"#;
        assert!(!heartbeat_stale_body(
            body,
            Some(42),
            200,
            Duration::from_secs(50)
        ));
    }

    #[test]
    fn malformed_or_missing_heartbeat_is_not_stale() {
        assert!(!heartbeat_stale_body(
            "junk",
            Some(42),
            200,
            Duration::from_secs(50)
        ));
        assert!(!heartbeat_stale_body(
            r#"{"beats":{"boot":1}}"#,
            Some(42),
            200,
            Duration::from_secs(50)
        ));
    }

    #[test]
    fn backoff_resets_after_stable_uptime() {
        assert_eq!(
            next_backoff(RESTART_MIN, Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(32), Duration::from_secs(2)),
            RESTART_MAX
        );
        assert_eq!(next_backoff(RESTART_MAX, STABLE_AFTER), RESTART_MIN);
    }

    #[test]
    fn crash_limit_is_three_consecutive_crashes() {
        assert_eq!(MAX_CRASH_RETRIES, 3);
        let first = next_consecutive_crashes(0, Duration::from_secs(2), false);
        let second = next_consecutive_crashes(first, Duration::from_secs(2), false);
        let third = next_consecutive_crashes(second, Duration::from_secs(2), false);
        assert_eq!((first, second, third), (1, 2, 3));
        assert!(third >= MAX_CRASH_RETRIES);
        assert!(second < MAX_CRASH_RETRIES);
    }

    #[test]
    fn crash_counter_resets_after_stable_uptime() {
        assert_eq!(
            next_consecutive_crashes(2, STABLE_AFTER, false),
            0,
            "stable child is not part of a crash loop"
        );
        assert_eq!(
            next_consecutive_crashes(2, STABLE_AFTER + Duration::from_secs(1), false),
            0
        );
    }

    #[test]
    fn crash_counter_resets_for_intentional_recycle() {
        assert_eq!(next_consecutive_crashes(2, Duration::from_secs(2), true), 0);
    }

    #[test]
    fn crash_counter_increments_only_short_unexpected_failures() {
        assert_eq!(
            next_consecutive_crashes(0, STABLE_AFTER - Duration::from_millis(1), false),
            1
        );
        assert_eq!(
            next_consecutive_crashes(u32::MAX, Duration::from_secs(1), false),
            u32::MAX,
            "counter saturates rather than wrapping"
        );
    }

    #[test]
    fn stderr_tail_is_bounded_to_newest_bytes() {
        let tail = StderrTail::default();
        tail.push_line(&"x".repeat(STDERR_CAPTURE_LIMIT));
        tail.push_line(&"y".repeat(STDERR_CAPTURE_LIMIT));
        tail.push_line("tail");
        let captured = tail.string();
        assert!(captured.len() <= STDERR_CAPTURE_LIMIT);
        assert!(captured.ends_with("tail\n"));
        assert!(captured.starts_with('y'));
        assert!(!captured.contains('x'));
    }

    #[test]
    fn stderr_tail_preserves_short_lines_in_order() {
        let tail = StderrTail::default();
        tail.push_line("first");
        tail.push_line("second");
        assert_eq!(tail.string(), "first\nsecond\n");
    }

    #[test]
    fn capped_buffer_handles_insertions_larger_than_capacity() {
        let mut buf = Vec::new();
        push_capped(&mut buf, b"abc", 4);
        push_capped(&mut buf, b"defghij", 4);
        assert_eq!(buf, b"ghij");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_forwarder_captures_final_line_and_eof() {
        let mut child = Command::new("sh")
            .args(["-c", "printf 'first\\n' >&2; printf 'final' >&2"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let capture = StderrTail::default();
        let task = spawn_stderr_forwarder(child.stderr.take().unwrap(), capture.clone());
        child.wait().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(capture.string(), "first\nfinal\n");
    }
}

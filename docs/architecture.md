# Blood workspace architecture

The Blood implementation is the workspace at the repository root ([README](../README.md)).
It keeps the same service boundary as the original implementation but
replaces the desktop clients with a Tailscale-gated web surface.

## Workspace layout

```text
./
  workspace.blood            # members, toolchain pin, capability grants
  package.lock               # pinned Blood packages
  scripts/check.sh           # blood check + blood test (used by CI)
  packages/verity-core/      # library: all runtime behavior
    src/
      config.blood           # config.toml, settings registry, home paths
      store.blood            # SQLite: bots, memory, kv, reminders schema
      reminders.blood        # one-shot/recurring reminder parsing + delivery rows
      history.blood          # Markdown transcript, daily files, compaction, search
      botapi.blood           # Telegram Bot API client (messages, reactions, uploads)
      harness.blood          # echo/pi/ACP provider selection + system prompt
      acp.blood              # ACP JSON-RPC over stdio, persistent sessions, drafts
      bridge.blood           # per-bot lanes, turns, markers, recovery, web chat
      turn_coord.blood       # burst coalescing and quiet-window timing
      mcp.blood              # mcp.json, ACP server JSON, connect links/pages
      mcp_server.blood       # Verity's own MCP server: JSON-RPC tools + stdio loop
      voice.blood            # ffmpeg conversion + transcription backends
      webhooks.blood         # signed webhook parsing and prompt formatting
      liveness.blood         # heartbeats and restart/asleep flags
      supervisor.blood       # serve child supervision, backoff, crash reports
      updater.blood          # hourly upstream ping, fast-forward, rebuild, notify
      web.blood              # HTTP/1.1 dashboard and JSON API
      tailscale.blood        # `tailscale serve` lifecycle
      pfp.blood              # deterministic avatar PNG rendering
      backup.blood           # 7z/tar archive creation and Bot API upload
      reply.blood            # split bubbles, Markdown chunking
      exec.blood             # child-process capture helpers
      timeutil.blood         # civil-date math and local time formatting
    tests.blood              # core unit tests
    marker_parity_tests.blood# Rust bridge marker-parity cases
    fixtures/marker_parity.md# human-readable marker fixture
  packages/verity-cli/       # `verity` binary: command parsing and wiring
    src/main.blood
```

## Runtime composition

`verity-cli` is the composition root. It provides the Blood host services and
opens SQLite with `sql.sqlite.Open` before calling into `verity-core`:

- `serve` opens the database and runs `bridge.serve`.
- `supervise` opens the database and runs `supervisor.run`, which spawns and
  monitors `serve` as a child process.
- `web` opens the database and runs `web.serve`; when enabled it also calls
  `tailscale serve --bg --https=443 http://127.0.0.1:<port>`.
- One-shot commands (`bot`, `settings`, `say`, `send`, `backup`, `history`,
  `clear`, `reset`) open the same database and use the same core services.

Core functions receive shared services explicitly through Blood's `needs`
mechanism (`sql.Db`, `http.Client`, `std.sys.Process`, `std.sys.Clock`,
`std.sys.Fs`, `std.sys.Env`, `std.sys.Stdio`). There is no ambient global
state; the database path and configuration home are derived from
`VERITY_HOME` or `~/verity`.

## Turn flow

1. `bridge.serve` starts one lane per registered bot (and watches for new
   bots). Each lane is a poller task plus a worker task sharing a
   `turn_coord.blood` coordinator: owner messages are coalesced, an in-flight
   generation is interrupted by newer messages, and the combined batch runs
   after the 5s quiet window (10s while the owner is typing, when a typing
   signal is available).
2. Messages are preprocessed (voice download/transcription, captions, quotes)
   and recorded in `kv` as pending turns for crash recovery.
3. `bridge.run_turn` builds a `TurnContext` (`harness.blood`) from memory,
   active reminders, teammates, workspace history, and MCP servers.
4. `harness.run` dispatches to echo, `pi`, or the ACP client. ACP handles
   initialize, persistent per-`(spec, bot)` session reuse, model/reasoning
   config options, permission requests, streamed chunks (with optional native
   draft streaming), and silence-based timeouts. The first turn of a session
   carries the full system prompt; later turns send only the new message.
5. `extract_markers` strips and parses `:::` control lines while leaving
   fenced code untouched. The bridge then applies memory, reminders, helpers,
   MCP links, backups, avatar regeneration (`:::pfp:::`), teammate handoffs,
   bot registration, and destructive confirmation quizzes.
6. Replies are split into bubbles and sent with Bot API `sendMessage`
   (legacy Markdown, falling back to plain text), then appended to Markdown
   history. The rich-message endpoint was intentionally not used after it was
   observed returning `ok` without delivering to the chat.

## Web surface

`web.blood` is a small raw HTTP/1.1 server on `web_bind` (default
`127.0.0.1:7743`). It serves the chat/status/settings dashboard and JSON routes
(`/api/chat`, `/api/status`, `/api/settings`, `/api/history`,
`/api/reminders`, `/api/webhook`, `/connect`). It makes no attempt to bind
publicly; `tailscale.blood` owns exposing it only to the tailnet through
`tailscale serve`.

## State and privacy

`config.toml`, `state.sqlite`, `mcp.json`, `bots/<slug>/history/`,
`backups/`, `deaths/`, and `.state/` live under the verity home. Credentials
are masked in settings output, and files holding secrets are chmodded `600`
where possible. The repository remains public; runtime data is gitignored.

## Verification

`scripts/check.sh` runs `blood check` and `blood test`. GitHub Actions executes
the same script on every push/PR via `.github/workflows/blood.yml`.

# Verity — agent notes

Telegram bots as AI teammates. Each bot is a real Telegram bot living in
DMs with the owner's user account; incoming messages run through a local
agent harness (Devin over ACP by default) and the bot replies. One
machine, one owner — DMs from anyone else are ignored.

## Workspace layout

- `crates/verity-core` — all machinery: `bridge.rs` (runtime: polling,
  turns), `mtproto.rs` (user-side session), `botapi.rs` (Bot API),
  `harness.rs` (echo/pi/ACP providers), `store.rs` (sqlite), `config.rs`
  (config + settings keys), `desktop.rs` (shared GUI backend),
  `backup.rs`, `api.rs` (optional mobile JSON API)
- `crates/verity-cli` — the `verity` binary: setup wizard, settings,
  serve, supervise, bot management
- `crates/verity-gui` — Rune desktop app; `worker.rs` is a thin adapter
  over `verity_core::desktop`
- `crates/verity-winui-host` — JSON-lines stdin/stdout bridge for the
  WinUI shell; also a thin adapter over `verity_core::desktop`

Do NOT duplicate backend logic into the frontends — it belongs in
`verity_core::desktop` (this was a deliberate refactor; both frontends
used to carry drifting copies).

## Build & verify

- `CARGO_INCREMENTAL=0 cargo check --workspace` — fast compile check
- `CARGO_INCREMENTAL=0 cargo test -p verity-core -p verity-gui -p verity-winui-host`
  — full suite, currently 83 + 7 + 3 tests
- Release binary: `cargo build --release -p verity-cli`
- Run: `verity serve` (foreground bridge), `verity supervise` (supervised)

## Privacy boundary (the repo is PUBLIC)

- Private data lives in the checkout by design — `config.toml`,
  `state.sqlite*`, `*.session`, `deaths/`, `media/`, backup staging
  (`*.part`, `*.7z`) — and must NEVER be committed or pushed. It is
  gitignored; do not `git add -f` or `git add -A` around that.
- Mechanical backstop: tracked `hooks/pre-push` refuses pushes
  containing those files or token/key-shaped content. It activates
  with `git config core.hooksPath hooks` (done on this machine; fresh
  clones need it once — mention it when onboarding a new install).

## Architecture rules that matter

- **ACP sessions are persistent.** `harness.rs` keeps one `devin acp`
  process per (spec, bot, model) lane and reuses its session. The first
  turn carries the full system prompt; later turns send only the new
  user message. Errors/timeouts poison the session so it respawns with
  full context. Don't reintroduce per-turn spawns.
- **Crash error contract**: harness errors must include exit status +
  last 200 chars of stderr (bounded) — tests enforce exact formatting.
- **No hard turn deadline**: ACP turns die only after `VERITY_TURN_TIMEOUT`
  seconds (default 900) of TOTAL agent silence — no stdout, no stderr.
  Active work never times out, however long it runs.
- **Pending turns**: every incoming message is written to sqlite before
  the turn starts; on boot the bridge re-runs leftovers. Keep it so.
- **Models are free-tier only** unless the user explicitly says
  otherwise: work lane default `swe-2-1-high`, chat lane
  `swe-2-flash-medium` (fast-lane heuristic `quick_prompt` in bridge.rs
  decides). Never default to lightning/paid variants.
- **Settings keys** live once in `verity_core::config::SETTINGS`; the
  CLI menu (`verity settings`), Telegram `/settings` + `/set`, and the
  GUI settings screen all edit through `Config::get/set` — add new keys
  there, not ad-hoc.
- **Markers**: agent replies may carry `:::…:::` markers the bridge
  strips and acts on (remember, send, quiz, backup, tell). Reply text is
  Telegram Rich Markdown.
- First bot is always the zero-question default `Verity` in the setup
  wizard; customization prompts are for additional bots only.

## Work-mode delegation

- Agents running work turns (the `devin acp` harness reading this file)
  are welcome — encouraged — to spawn as many subagents as a task needs,
  in parallel where independent. Use **SWE-2.1-high** for substantial
  work and swe-2-flash only for trivial lookups.
- Chat turns (small talk, quick questions) should just answer directly;
  delegation is for real work.

## Conventions

- Rust 2024, async tokio, `tracing` for logs (bridge), anyhow in cli,
  crate `Error` in core.
- Bot replies are chat-casual: no salutations, terse.
- Config/session/sqlite live in the verity home (this machine: the repo
  checkout itself, `~/verity/config.toml`).
- Telegram is both UI and backup medium: periodic 7z backups of the home
  go into the owner's DM with the lead bot.

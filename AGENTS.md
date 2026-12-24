# Verity — agent notes

Telegram bots as AI teammates. Each bot is a real Telegram bot living in
DMs with the owner's user account; incoming messages run through a local
agent harness (Agentastic Code Free High over ACP by default) and the bot replies. One
machine, one owner — DMs from anyone else are ignored.

## Workspace layout

- `crates/verity-core` — all machinery: `bridge.rs` (runtime: polling,
  turn orchestration), `turn_coord.rs` (per-bot turn/reply timing),
  `harness.rs` (echo/pi/ACP providers), `history.rs` (Markdown history
  and auto-compaction), `reminders.rs` (unified reminders), `mcp.rs`
  (MCP connect-link plumbing), `voice.rs` (incoming voice-note CPU
  transcription), `mtproto.rs` (user-side session), `botapi.rs` (Bot
  API), `store.rs` (sqlite), `config.rs` (config + settings keys),
  `desktop.rs` (shared GUI backend), `backup.rs`, `api.rs` (mobile JSON
  API + webhooks/MCP endpoints), `supervisor.rs`, `deathwatch.rs`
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
  `mcp.json`, `state.sqlite*`, `*.session`, `deaths/`, `media/`,
  `history/`, `bots/`, `models/`, backup staging (`*.part`, `*.7z`) —
  and must NEVER be committed or pushed. It is gitignored; do not
  `git add -f` or `git add -A` around that.
- Mechanical backstop: tracked `hooks/pre-push` refuses pushes
  containing those files or token/key-shaped content. It activates
  with `git config core.hooksPath hooks` (done on this machine; fresh
  clones need it once — mention it when onboarding a new install).

## Architecture rules that matter

- **Single persistent ACP session per bot** (`(spec, bot)`). `harness.rs`
  keeps one `agentastic acp` process per bot lane and reuses its session.
  Model switches happen dynamically over ACP `session/set_config_option`;
  `agentastic:code-free-high` maps to `model = "agentastic:code-free"` +
  the agent's reasoning option (`reasoning_effort` on Agentastic,
  `thought_level` on Devin, resolved from the advertised option
  category). The first turn carries the full system prompt;
  later turns send only the new user message. Errors/timeouts poison the
  session so it respawns with full context. Don't reintroduce per-turn
  spawns or per-model lanes.
- **One main conversational thread + work-model subagents.** The main
  thread chats naturally and keeps full continuity; all real work —
  coding, self-edits, Notion/MCP queries, web research, file work — is
  delegated to parallel **Agentastic Code Free High** subagents. Don't turn the owner's
  DM into a raw coding transcript.
- **Zero visible slash commands.** Bots call `deleteMyCommands` on boot;
  only hidden dev commands exist (`/reset`, `/clear`, `/backup`,
  `/settings`, `/set`). Never tell the owner to type commands when a
  natural chat interaction can handle it.
- **Markdown history.** `bots/<slug>/history/` holds `latest.md`, daily
  files at `YYYY/MM/YYYY-MM-DD.md`, weekly summaries at
  `summaries/YYYY-Www.md`, and monthly summaries at `summaries/<month>.md`.
  History is searchable and auto-compacted; don't replace it with
  sqlite-only memory or unbounded prompt transcripts.
- **3-retry crash limit + Agentastic crash watcher.** The supervisor
  retries a crashing bridge 3 times, then declares it dead and runs
  the work model (Agentastic Code Free High, with subagents) to write a
  death report and DM it to the owner. Keep reports in `deaths/`
  actionable and private.
- **Per-bot workspace folders.** Bot turns run in `~/verity/bots/<slug>/`;
  the self-edit repo stays at `~/verity`. Scratch work belongs in the bot
  workspace; Verity behavior changes belong in the public repo and follow
  the privacy boundary.
- **Dynamic reply timing.** The first message gets a 0s delay. If another
  message lands while a reply is generating (before it is sent), cancel the
  unsent draft and wait 5s — 10s when the owner is actively typing or
  composing a draft — so bursty texts become one natural answer.
- **Telegram-native capabilities.** Native streaming is configurable via
  `stream_replies = off | draft | rich_draft`; `:::split:::` sends one reply
  as multiple bubbles; incoming voice notes get CPU transcription (incoming
  only); webhooks arrive as `POST /api/webhook[/:bot]`; MCP connections use
  the connect-link UI (`/connect?t=...`); reminders are unified behind
  `:::remind:::`.
- **Crash error contract**: harness errors must include exit status +
  last 200 chars of stderr (bounded) — tests enforce exact formatting.
- **No hard turn deadline**: ACP turns die only after `VERITY_TURN_TIMEOUT`
  seconds (default 900) of TOTAL agent silence — no stdout, no stderr.
  Active work never times out, however long it runs.
- **Pending turns**: every incoming message is written to sqlite before
  the turn starts; on boot the bridge re-runs leftovers. Keep it so.
- **Models are free-tier only** unless the user explicitly says
  otherwise: work/subagent default `agentastic:code-free-high`, chat
  default `agentastic:code-free-low` (fast-lane heuristic `quick_prompt`
  in bridge.rs decides). Never default to lightning/paid variants.
- **Settings keys** live once in `verity_core::config::SETTINGS`; the
  CLI menu (`verity settings`), Telegram `/settings` + `/set`, and the
  GUI settings screen all edit through `Config::get/set` — add new keys
  there, not ad-hoc.
- **Markers**: agent replies may carry `:::…:::` markers the bridge
  strips and acts on (remember, send, quiz, backup, tell, remind, split).
  Reply text is Telegram Rich Markdown.
- First bot is always the zero-question default `Verity` in the setup
  wizard; customization prompts are for additional bots only.

## Work-mode delegation

- The main conversational thread answers small talk and quick questions
  directly. Real work is delegated to parallel **Agentastic Code Free
  High** subagents; those agents are welcome — encouraged — to spawn
  further subagents as a task needs, in parallel where independent. Use
  `agentastic:code-free-low` only for trivial lookups.
- Keep the user-facing reply chat-casual while work runs; don't paste
  delegate transcripts into the DM unless the owner asks.

## Conventions

- Rust 2024, async tokio, `tracing` for logs (bridge), anyhow in cli,
  crate `Error` in core.
- Bot replies are chat-casual: no salutations, terse.
- Config/session/sqlite live in the verity home (this machine: the repo
  checkout itself, `~/verity/config.toml`).
- Telegram is both UI and backup medium: periodic 7z backups of the home
  go into the owner's DM with the lead bot.

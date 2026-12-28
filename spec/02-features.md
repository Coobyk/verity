# 02 — Feature matrix

| Area | Feature | Inputs | Behavior / output | Priority |
|---|---|---|---|---|
| Bridge | Polling | Bot API `getUpdates` per bot lane | Owner DMs only; offset advanced; 409 backoff | P0 |
| Bridge | Burst coalescing | Owner messages | 0s for a single message; 5s quiet window after an interrupt; 10s while owner typing (needs MTProto) | P0 |
| Bridge | Pending-turn recovery | sqlite `pending:` kv | Re-run leftovers on boot, drop the record on success | P0 |
| Bridge | Hidden commands | `/settings`, `/set k v`, `/clear`, `/reset`, `/backup` | Inline handling, no visible slash menu | P0 |
| Bridge | Reactions | work lane | 👀 while generating, ✅ when helpers spawned, ⚠️ on failure | P1 |
| Bridge | Progress message | slow turns | After 12s a `⏳ working…` message, edited every 20s, deleted on reply | P1 |
| Markers | `remember k = v` | marker line | Persist memory | P0 |
| Markers | `remind when \| text`, `remind_cancel id` | marker line | Create/cancel reminders | P0 |
| Markers | `tell name: text` | marker line | Hand off to a teammate (depth ≤ 2) | P0 |
| Markers | `spawn label: task` | marker line | Up to 3 helpers, folded as `<details>` | P1 |
| Markers | `mcp_link [preset]` | marker line | Send a private MCP connect link | P0 |
| Markers | `split` | marker line | Split into separate bubbles | P0 |
| Markers | `silent` | marker line | Suppress an empty proactive reply | P1 |
| Markers | `backup` | marker line | Archive home and upload to owner | P1 |
| Markers | `pfp [seed]` | marker line | Render avatar and `setProfilePhoto` | P2 |
| Markers | `restart` / `shutdown` | marker line | Exit bridge; supervisor restarts on restart | P0 |
| Markers | `clear` / `clearchat` / `reset` | marker line | Confirmation quiz (callback buttons) | P1 |
| Markers | `bot_new name \| token \| instructions \| provider` | marker line | Register a new teammate | P1 |
| Harness | Providers | bot.provider | `echo`, `pi`, `acp:<cmd>` (default agentastic acp) | P0 |
| Harness | ACP session | JSON-RPC/stdio | Persistent per (spec, bot); model/reasoning config options; permission auto-allow; idle timeout `VERITY_TURN_TIMEOUT` (900s) | P0 |
| Harness | Streaming | `stream_replies` | `off` / `draft` / `rich_draft` via Bot API drafts | P1 |
| Harness | Cancellation | interrupt | Abort the live ACP child; discard the reply | P0 |
| History | Markdown files | turns | `latest.md`, `history/YYYY/MM/DD`, compaction, summaries | P0 |
| Reminders | Parsing | natural language | `when` spec parsing, recurring; due firing by serve | P0 |
| MCP | Registry | `mcp.json` | CRUD, ACP server JSON, tokens, `/connect` page | P1 |
| Voice | Transcription | ogg/oga/opus/mp3/m4a/wav | ffmpeg → 16 kHz mono; custom cmd / sherpa-onnx / whisper | P1 |
| Voice | Installer | linux x86_64 | Pinned sherpa-onnx runtime + int8 whisper tiny/base into `~/verity/models/voice` | P1 |
| Store | SQLite | state.sqlite | bots, memory, kv, reminders | P0 |
| Config | TOML + settings | config.toml | settings registry, defaults, masks | P0 |
| Supervisor | Child lifecycle | serve | backoff, 3-crash limit, death report, `--self-update` | P1 |
| Webhooks | Signed delivery | `POST /api/webhook[/:bot]` | HMAC-verified, formats a prompt, runs a turn | P1 |
| Web | Dashboard + JSON API | `verity web` | chat/status/settings, `/api/*`, tailscale serve | P1 |
| Deathwatch | Report delivery | `deaths/*.md` | DM as Markdown + document, ledger dedupe | P2 |
| CLI | Commands | argv | setup/settings/config/bot/say/send/history/clear/reset/backup/serve/supervise/web/death-watch/status/version | P0 |

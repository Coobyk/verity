# Verity Rust → Blood parity

Historical record of the Rust → Blood port. The Rust workspace has been
replaced: the Blood workspace now lives at the repository root
([`packages/`](packages), [README](README.md)).
Spec: [`spec/`](spec/README.md).

## Status legend

- **Port** — implemented and covered by tests / E2E.
- **Difference** — intentional or behaviorally equivalent variation.
- **Gap** — not ported (reason stated).

## Feature inventory

| Area | Rust source | Blood module | Status | Evidence |
|---|---|---|---|---|
| Config + settings | config.rs | config.blood | Port | settings tests |
| SQLite store | store.rs | store.blood | Port | store tests |
| Reminders | reminders.rs | reminders.blood | Port | reminder tests |
| History | history.rs | history.blood | Port | history tests |
| Bot API | botapi.rs | botapi.blood | Port | mocked E2E |
| Fast-lane routing | bridge.rs | bridge.blood | Port | `quick prompt routing…` |
| Marker parsing | bridge.rs | bridge.blood | Port | marker parity fixture |
| Turn coordination (5s/10s) | turn_coord.rs | turn_coord.blood | Port (10s needs typing signal) | `turn_coord_tests.blood` |
| Per-bot lanes | bridge.rs | bridge.blood | Port | mock Bot API E2E |
| Early ACP cancellation | harness.rs | acp.blood, bridge.blood | Port | code path + manual |
| Persistent ACP sessions | harness.rs | acp.blood | Port | `acp session persists across turns` |
| ACP model/reasoning switch | harness.rs | acp.blood | Port | model splitting test |
| Native draft streaming | reply.rs | acp.blood, botapi.blood | Port | code path (unverified live) |
| Progress message (⏳) | bridge.rs | bridge.blood | Port | code path (12s/20s) |
| Reply splitting (UTF-16/fences) | rich.rs, reply.rs | reply.blood | Port | `reply splitting counts utf16…` |
| MCP registry/connect | mcp.rs | mcp.blood | Port | MCP JSON test |
| Voice transcription | voice.rs | voice.blood | Port | custom-cmd E2E |
| Voice model installer | voice.rs | voice.blood | Port | code path (download+extract) |
| Webhooks | webhooks.rs | webhooks.blood | Port | webhook tests |
| Backup | backup.rs | backup.blood | Port | backup E2E (7z) |
| Supervisor + backoff | supervisor.rs | supervisor.blood | Port | restart backoff test |
| Crash reports | deathwatch.rs | deathwatch.blood, supervisor.blood | Port (no AI enrichment) | report-bot test |
| `death-watch` CLI | deathwatch.rs | main.blood, deathwatch.blood | Port | `verity death-watch` |
| PFP avatars | pfp.rs (BallsMaker) | pfp.blood | Port | BallsMaker geometry + scanline rasterizer |
| Web surface | (desktop.rs/api.rs) | web.blood, tailscale.blood | Difference (by request) | `/api/health` E2E |
| Self-update | selfupdate.rs | supervisor.blood | Port (simplified: git pull + blood build) | code path |
| MTProto user session | mtproto.rs | mtproto.blood, mtproto_msg.blood, mtproto_tl.blood, mtproto_client.blood | Port (live login unverified) | DH handshake verified live against DC2; AES-256/IGE FIPS-197 tested; 60 tests |
| Rune desktop GUI / WinUI host | verity-gui, verity-winui-host | — | Difference (replaced by web) | — |
| AI death-report enrichment | deathwatch.rs | deathwatch.blood | Port | code path |
| Parallel `:::spawn:::` helpers | bridge.rs | bridge.blood | Port | code path |
| Setup keys (`vsk1.`) | setupkey.rs | setupkey.blood, main.blood | Port | code path |
| Typing keepalive | bridge.rs | bridge.blood | Port | progress loop |

## Remaining gaps

1. **MTProto** — the user-side client is implemented in Blood:
   `aes.blood` (AES-256 + IGE, FIPS-197 tested), `mtproto.blood` (abridged TCP,
   DH authorization key — verified live against Telegram DC2), `mtproto_msg.blood`
   (MTProto 2.0 message encryption), `mtproto_tl.blood` (TL codec),
   `mtproto_srp.blood` (2FA SRP), `mtproto_updates.blood` (updates stream),
   `mtproto_client.blood` (session, RPC with invokeWithLayer/initConnection,
   login, 2FA, send, history, typing, online, resolveUsername),
   `botfather.blood` (bot creation) and `typing.blood` (owner-typing tracker
   wired into the coordinator's 10s window). CLI: `verity login`,
   `verity say` (user session), `verity bot newbot`.
   Also wired: `self_user`, `clear_chat` (messages.deleteHistory), `send_file`
   (upload.saveBigFilePart + messages.sendMedia), `send_reaction`
   (messages.sendReaction), and BotFather `my_bots`/`delete_bot`/`bf_send`.
   `messages.getBotCallbackAnswer` + `botCallbackAnswer` parsing round out the
   BotFather button flow.
   Live-verified against Telegram (phone login with SMS code + 2FA SRP,
   is_authorized, contacts.resolveUsername, messages.sendMessage,
   messages.getHistory) — along the way: msg_container + rpc_result handling,
   rpc_error inside rpc_result, bad_server_salt retry, PHONE_MIGRATE_x DC
   redirect + re-handshake, gzip_packed responses, TL vector constructor,
   and bare `flags.0?true` fields in account.password.
   Deliberately not ported (GUI-only in the Rust build, no surface in the
   Blood web UI): sticker-pack browsing/download and the BotFather mini-app
   editor (`create_mini_app`, `mini_app_card`, `mini_app_set_url`).
2. **Desktop clients** — replaced by the web surface (as requested).

## Verification

- `blood check` — ok.
- `blood test` — 60/60 passing.
- Local build: `blood build verity.cli.main` → `verity 0.1.0 (Blood rewrite)`.
- E2E (mock Telegram): burst coalescing (two messages → one combined reply
  after the quiet window); mid-generation interrupt (second message aborts
  the first turn, single combined reply).
- Fresh Heaven sandbox (0.0.24): pkg fetch (9 verified deps), check, 36/36
  tests, CLI build, `--version`, `verity web` `/api/health` → `{"ok": true}`.
- BallsMaker avatar renderer spot-checked by rendering seeds 1/2/7 at 256×256
  (flower / star / capsule with eyes, seeded hue, `#f9f9f9` field).

## Legacy source note

The Rust workspace is intentionally retained at the repository root as the
source of truth (the port lives in `blood/`). `scan_legacy_sources.py` reports
the Rust files by design; they are not build dependencies of the Blood
workspace.

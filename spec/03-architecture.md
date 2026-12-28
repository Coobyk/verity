# 03 — Architecture

The Blood port mirrors the Rust workspace's service boundary while replacing
the desktop clients with a web surface.

## Modules (`crates/verity-core` → `blood/packages/verity-core/src`)

| Rust | Blood | Responsibility |
|---|---|---|
| config.rs | config.blood | config.toml, settings registry, paths |
| store.rs | store.blood | SQLite bots/memory/kv/reminders |
| reminders.rs | reminders.blood | reminder parsing + due list |
| history.rs | history.blood | Markdown history + compaction |
| botapi.rs | botapi.blood | Telegram Bot API client |
| harness.rs | harness.blood, acp.blood | providers, ACP JSON-RPC, sessions |
| bridge.rs | bridge.blood | lanes, turns, markers, recovery, web chat |
| turn_coord.rs | turn_coord.blood | burst coalescing, quiet windows |
| mcp.rs | mcp.blood | mcp.json, ACP server JSON, connect links |
| voice.rs | voice.blood | ffmpeg + transcriber + installer |
| webhooks.rs | webhooks.blood | signed webhook parsing |
| liveness.rs | liveness.blood | heartbeat, restart/asleep flags |
| supervisor.rs | supervisor.blood | child supervision, backoff, crash reports |
| deathwatch.rs | deathwatch.blood | death report delivery + ledger |
| rich.rs / reply.rs | reply.blood | bubble split, UTF-16 splitting, drafts |
| pfp.rs | pfp.blood | deterministic avatar PNG |
| api.rs / desktop.rs | web.blood, tailscale.blood | HTTP JSON API + Tailscale exposure |
| backup.rs | backup.blood | 7z/tar archive + upload |
| mtproto.rs | (not ported) | user-side Telegram session |

## Runtime composition

`verity-cli` is the composition root and provides host services.

- `serve` → `bridge.serve`: one lane per bot (poller + worker), a manager loop
  for housekeeping (heartbeat + reminders + new/removed bots).
- `supervise` → `supervisor.run`: spawns/monitors `serve`, 3-crash limit,
  death reports, optional self-update.
- `web` → `web.serve`: raw HTTP/1.1 dashboard/API; `tailscale serve` exposes
  it on the tailnet.
- One-shot commands open the database directly.

## Turn flow

1. Poller receives updates → `intake_update` (commands/callbacks inline).
2. Plain owner text becomes a `PendingMsg` pushed into the coordinator.
3. Worker polls `ready`; a burst waits out the quiet window.
4. `run_turn_cancel` builds `TurnContext`, runs the harness (ACP), handles
   markers, sends the reply, stores history.
5. A newer message raises the cancel flag → the ACP child is aborted and the
   batch is requeued.

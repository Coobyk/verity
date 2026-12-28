# 08 — Non-functional

## Security and privacy

- The repository is public: config.toml, state.sqlite, *.session, history,
  media, backups, deaths must never be committed.
- Settings output masks secrets (`••••`); secret files are chmod 600 where
  possible.
- Webhooks require `x-webhook-secret` (defaults to `api_token`); mismatches
  return 401.
- The web surface binds loopback and is exposed only via `tailscale serve`.
- ACP permission requests are auto-approved for the owner's own bots.

## Performance

- One poller + one worker thread per bot; bots run concurrently.
- Poll interval: 300ms idle, 500ms manager loop, 10s death-watch loop.
- Long agent work is not timed out unless silent (`VERITY_TURN_TIMEOUT`).
- SQLite is the shared state store (WAL).

## Reliability

- Pending turns are written to sqlite before the turn starts and re-run on
  boot after a crash.
- Supervisor: 3-crash limit (short uptime) → death report + asleep flag;
  intentional restarts reset the backoff.
- ACP child processes are aborted on cancel/failure and on bridge shutdown.

## Platform

- Blood toolchain pinned in `blood/workspace.blood` (0.0.24).
- Linux x86_64 is the primary target (voice installer supports it only).

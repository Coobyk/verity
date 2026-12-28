# Verity port specification (Rust → Blood)

Source of truth: the Rust workspace at the repository root
(`crates/verity-core`, `crates/verity-cli`, `crates/verity-gui`,
`crates/verity-winui-host`), read at the current `main` checkout.
Port target: the standalone Blood workspace under [`../blood/`](../blood/README.md).

- **License / classification**: the source repository is Coobyk's own Verity
  workspace (public). Porting is permitted; the Rust sources are retained as
  the source of truth and historical implementation.
- **Scope**: full service parity for the bridge, ACP harness, history,
  reminders, MCP, voice, storage, settings, supervisor, backup, webhooks, and
  the CLI. Desktop GUIs (Rune/WinUI) are intentionally replaced by a
  Tailscale-gated web surface, as requested. MTProto is the one unported
  subsystem (see `PARITY.md`).
- **Destination**: `blood/` inside the same repository, on the workspace's
  current branch.
- **Platforms**: Linux (x86_64) is the primary target; Blood's std handles the
  OS layer.

## Files

- [01-overview.md](01-overview.md) — problem, users, capabilities, non-goals
- [02-features.md](02-features.md) — complete feature matrix
- [03-architecture.md](03-architecture.md) — modules, data flow, runtime
- [04-data-and-formats.md](04-data-and-formats.md) — config, sqlite, history, files
- [05-interfaces.md](05-interfaces.md) — CLI, HTTP API, Telegram surface
- [06-user-flows.md](06-user-flows.md) — end-to-end journeys
- [07-behavior-and-edge-cases.md](07-behavior-and-edge-cases.md) — limits, ordering, quirks
- [08-nonfunctional.md](08-nonfunctional.md) — security, privacy, performance
- [09-build-and-install.md](09-build-and-install.md) — build and run steps
- [10-parity-test-plan.md](10-parity-test-plan.md) — checks and acceptance criteria
- [11-assets.md](11-assets.md) — media / models / external renderers

## Parity result

[`../PARITY.md`](../PARITY.md) records the feature-by-feature status, the
verification evidence, and the remaining gaps.

## Glossary

- **Bot** — a Telegram bot (Bot API token) with a name, provider, and
  instructions.
- **Owner** — the single Telegram user allowed to talk to the bots.
- **Turn** — one owner message (or coalesced burst) processed by the harness.
- **Marker** — a `:::verb:::` line the bridge strips and acts on.
- **Lane** — the per-bot poller + worker pair sharing a turn coordinator.

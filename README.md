# Verity

A Blood implementation of Verity: named Telegram teammates, an ACP agent
harness, Markdown history, reminders, MCP connect links, voice-note
transcription, SQLite storage, settings, a portable supervisor, and a
Tailscale-gated web surface.

## Build and test

```sh
cd blood
blood pkg lock
blood check
blood test
blood build verity.cli.main -o ./build/verity
```

For a single dev/CI gate, run the checked-in script:

```sh
./scripts/check.sh
```

It runs `blood pkg fetch` (so a fresh clone/CI has the pinned packages),
`blood check`, and `blood test`, exiting non-zero on the first failure; CI
invokes it directly via `.github/workflows/blood.yml`. During development:

```sh
blood check packages/verity-core/src/bridge.blood   # focused compile check
blood test -k "reminder"                            # run matching tests
blood lint                                          # advisory lints
```

Build the CLI binary and inspect its version:

```sh
blood build verity.cli.main -o ./build/verity
./build/verity --version      # or: verity version / verity -V
```

Requirements: the `blood` toolchain (0.0.23+), `ffmpeg` for voice notes,
`7z` or `tar` for backups, and `tailscale` for the tailnet web surface.

For local end-to-end tests, `VERITY_API_BASE` overrides the Telegram Bot API
base URL (for example `VERITY_API_BASE=http://127.0.0.1:18081` pointing at a
mock server). The CLI's HTTP client permits loopback cleartext for this.

## Layout

- `packages/verity-core` — library:
  - `config.blood` — `config.toml`, settings registry, masking, home layout
  - `store.blood` — SQLite (bots, memory, kv, reminders, pending turns)
  - `reminders.blood` — natural-language one-shot and recurring reminders
  - `history.blood` — `latest.md`, daily files, compaction, search
  - `botapi.blood` — Telegram Bot API client (rich messages, reactions, uploads)
  - `harness.blood`, `acp.blood` — echo/pi/ACP providers and JSON-RPC over stdio
  - `bridge.blood` — polling loop, turn orchestration, markers, recovery, web chat
  - `turn_coord.blood` — per-bot burst coalescing and reply-timing state
  - `mcp.blood` — `mcp.json`, ACP server serialization, connect tokens/pages
  - `mcp_server.blood` — Verity's own MCP server (tools for remember/remind/send/ask), stdio + `/mcp`
  - `voice.blood` — ffmpeg + custom command/whisper/sherpa-onnx transcription
  - `webhooks.blood` — signed webhook parsing and prompt formatting
  - `liveness.blood`, `supervisor.blood` — heartbeats, restart flags, crash limit
  - `updater.blood` — hourly upstream check, fast-forward + rebuild + version label
  - `web.blood`, `tailscale.blood` — raw HTTP/1.1 server, dashboard/API, Tailscale
  - `pfp.blood` — BallsMaker avatar geometry + rasterizer + PNG encoder
  - `aes.blood` — AES-256 block cipher, IGE mode, DH key derivation (MTProto foundation)
  - `backup.blood`, `reply.blood`, `exec.blood`, `timeutil.blood`
- `packages/verity-cli` — the `verity` binary
- `packages/verity-core/tests.blood` — unit tests (settings, store, reminders,
  history, markers, reply splitting, webhooks, MCP, ACP model mapping, echo bridge)
- `packages/verity-core/marker_parity_tests.blood` and
  `packages/verity-core/fixtures/marker_parity.md` — marker extraction cases
  mirrored from the Rust bridge (`:::remember`, `:::remind`, `:::split`,
  `:::mcp_link`, `:::restart`, fenced-code handling, malformed input)

## CLI

```sh
verity setup
verity settings [key value]
verity config --api-id N --api-hash H --api-token T --api-bind ADDR
verity login [--phone NUM] [--code CODE]   # log in the user-side MTProto session
verity bot list | bot new NAME TOKEN [PROVIDER] [INSTRUCTIONS] | bot newbot NAME USERNAME | bot remove NAME
verity say BOT TEXT          # run a prompt as the owner and deliver to Telegram
verity send BOT TEXT         # post as the bot into the owner DM
verity history BOT [--limit N]
verity clear BOT | clear-chat BOT | reset
verity backup
verity serve                 # bridge loop
verity supervise [--self-update]
verity web [--bind ADDR] [--no-tailscale]
verity mcp [--bot NAME]      # serve the Verity MCP server over stdio
verity death-watch           # DM new death reports to the owner
verity getsetupkey           # print a vsk1. key that restores this install
verity --setupkey KEY        # restore an install from a vsk1. key
verity status
```

`VERITY_HOME` overrides the default `~/verity` home. `config.toml` keeps the
same settings as the Rust build; `web_bind` (default `127.0.0.1:7743`) and
`tailscale_serve` (default `true`) are added for the browser surface.

## Web surface and Tailscale

`verity web` starts a small HTTP/1.1 server on `web_bind` and, unless
`--no-tailscale` is passed (or `tailscale_serve = false`), runs:

```sh
tailscale serve --bg --https=443 http://127.0.0.1:<port>
```

That exposes the UI only on the tailnet at `https://<machine>.<tailnet>.ts.net/`.
The dashboard has three tabs:

- **Chat** — pick a teammate and run a turn from the browser; replies stay in
  the browser (`POST /api/chat`).
- **Status** — bridge heartbeat, roster, active reminders.
- **Settings** — edit every setting with secret masking.

API routes: `GET /api/health`, `GET /api/status`, `GET /api/bots`,
`GET|POST /api/settings`, `POST /api/chat`, `GET /api/history`,
`GET|POST /api/reminders`, `GET|POST /connect` (MCP connect flow),
`POST /mcp` (Verity MCP over streamable HTTP; pass `?bot=<name>` for tools
that need a bound bot), and `POST /api/webhook[/:bot]` (verified with
`x-webhook-secret`).

## Behaviour notes and current gaps

- Telegram bots talk through the Bot API; the user-side MTProto session is
  available via `verity login [--phone NUM] [--code CODE]`. `say` sends the
  prompt as the logged-in user (resolving the bot's username to its peer), while
  `send` stays on the Bot API. `owner_id` in `config.toml` is still required
  for the bridge to accept DMs.
- The Rune desktop GUI and WinUI host are not ported; the Tailscale web surface
  replaces them.
- ACP sessions are persistent per `(provider spec, bot)` (same as the Rust
  runtime): the first turn sends the full system prompt, later turns send only
  the new user message, model/reasoning switches go through
  `session/set_config_option`, and a failed or timed-out turn poisons the
  session so the next turn reconnects with full context.
- Native draft streaming is on by default (`stream_replies = rich_draft`;
  `off | draft | rich_draft` via `sendMessageDraft` / `sendRichMessageDraft`,
  throttled previews, silent fallback to a normal reply on failure).
- Dynamic reply timing mirrors the Rust coordinator in `turn_coord.blood`: each
  bot runs its own lane (a poller and a worker sharing one coordinator), the
  first message starts immediately, a message arriving while a reply is still
  generating interrupts it (the unsent draft is discarded) and the coalesced
  batch waits out the quiet window — 5s, or 10s while the owner is typing
  (typing state comes from the MTProto update stream, `typing.blood`). Bursts
  are joined with newlines and answered against the newest message id.
- Bots run concurrently: `serve` starts one lane per bot and picks up newly
  registered bots while running.
- Voice transcription normalizes through `ffmpeg` and uses `voice_cmd`,
  `whisper-cli`, or the bundled sherpa-onnx runtime. On linux x86_64 the
  pinned sherpa-onnx runtime plus int8 Whisper model (`tiny` default, `base`
  selectable) are downloaded once into `~/verity/models/voice`, mirroring the
  Rust installer.
- Incoming photos and documents are downloaded into `media/<bot>/<message id>.<ext>`
  and the local path is included in the prompt, so the agent can open them.
- Slow turns (12s+) post one `⏳ working…` progress message, edit it every 20s
  with the elapsed count, and delete it when the reply lands.
- Hourly self-update: every 3600s the bridge pings its git upstream, fast-
  forwards and rebuilds the binary in place when it is behind, DMs the owner
  `Verity updated to <version>` (tag, or short sha when untagged), and asks
  the supervisor to recycle `serve` into the new build.
- `aes.blood` (AES-256 + IGE) and `mtproto*.blood` (DH handshake, MTProto 2.0
  message layer, TL auth/messages codec, session + RPC client).
- `verity death-watch` watches `~/verity/deaths` and DMs each new Markdown
  report to the owner (Markdown body + document), remembering sent filenames
  in `~/.local/state/verity-deaths-sent`. AI enrichment of watchdog reports
  is not ported.
- Cancellation is early: an interrupting message aborts the live ACP child.
  `:::spawn:::` helpers run in parallel on their own ACP sessions (up to three).
- `verity getsetupkey` packs an AES-encrypted 7z setup archive into the owner
  DM and prints a `vsk1.` key; `verity --setupkey <key>` downloads and unpacks
  it into the verity home.
- `:::pfp:::` / `:::pfp <seed>:::` renders a BallsMaker avatar (the same seeded
  silhouette geometry, palette, and stadium eyes ported from the pfp crate)
  with a small scanline rasterizer and PNG encoder, then uploads it with
  `setProfilePhoto`.
- The fast-lane routing heuristic (`quick_prompt`, work vocabulary, object
  words, `VERITY_FAST_MODEL`) is ported from the Rust bridge.
- The web server handles one request at a time, which suits a single-owner
  tailnet service.
- Replies are delivered with `sendMessage` plus Markdown/plain fallbacks. The
  Telegram rich-message endpoint returned `ok:true` without delivering messages
  in live testing, so it is not on the default send path.

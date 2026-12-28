# 05 — Interfaces

## CLI (`verity`)

```
verity setup
verity settings [key value]
verity config [--api-id N] [--api-hash H] [--api-token T] [--api-bind A]
verity bot list | new NAME TOKEN [PROVIDER] [INSTRUCTIONS] | remove NAME | rename OLD NEW
verity say BOT TEXT
verity send BOT TEXT
verity history BOT [--limit N]
verity clear BOT | clear-chat BOT
verity reset
verity backup
verity serve [--echo] [--no-context]
verity supervise [--self-update]
verity web [--bind ADDR] [--no-tailscale]
verity death-watch
verity status
verity version | --version | -V
```

Exit codes: `0` ok, `1` failure.

## Web dashboard and JSON API

`verity web` serves HTTP/1.1 on `web_bind` (default `127.0.0.1:7743`) with
`GET /`, and:

- `GET /api/health` → `{"ok": true}`
- `GET /api/status` → heartbeat/build/roster/reminders
- `GET /api/bots`, `GET /api/history?bot=…`
- `GET|POST /api/settings` — masked values; POST `{key, value}`
- `POST /api/chat` — `{bot, text}` → `{ok, reply}`
- `GET|POST /api/reminders`
- `GET|POST /connect` (MCP connect flow)
- `POST /api/webhook[/:bot]` — requires `x-webhook-secret`

When not disabled, `tailscale serve --bg --https=443 http://127.0.0.1:<port>`
exposes the surface on the tailnet only.

## Telegram Bot API

- `getUpdates` long-poll (0s timeout) with offset tracking; 409 backoff.
- `sendMessage` with legacy Markdown, fallback to plain text.
- `sendMessageDraft` / `sendRichMessageDraft` when streaming is on.
- `setMessageReaction`, `sendChatAction`, `getFile`, `setProfilePhoto`,
  `sendDocument`.

## Agent harness protocol

ACP JSON-RPC over stdio: `initialize` → `session/new` (with `mcpServers` and
config options) → `session/set_config_option` (model + reasoning) →
`session/prompt`; `session/update` chunks accumulate the reply; permission
requests are auto-answered with the first `allow_*` option; `session/request_permission`
and unknown requests get handled/answered.

# 04 — Data and formats

## Home directory (`VERITY_HOME` or `~/verity`)

- `config.toml` — settings (see below).
- `state.sqlite` — bots, memory, kv, reminders.
- `mcp.json` — MCP server registry.
- `bots/<slug>/` — per-bot workspace, `history/latest.md`, `history/YYYY/MM/DD.md`,
  `history/summaries/YYYY-Www.md`, `history/summaries/<month>.md`.
- `backups/`, `deaths/`, `models/voice/`, `*.session`.

## Settings (`verity_core::config::SETTINGS`)

| key | default | secret |
|---|---|---|
| work_model | agentastic:code-free-high | no |
| chat_model | agentastic:code-free-low | no |
| stream_replies | rich_draft (off/draft/rich_draft) | no |
| public_url | "" | no |
| webhook_secret | "" | yes |
| voice_cmd | "" | no |
| voice_model | "" | no |
| api_id | "" | no |
| api_hash | "" | yes |
| owner_id | "" | no |
| pi_bin | "pi" | no |
| api_bind | "" | no |
| api_token | "" | yes |
| web_bind | 127.0.0.1:7743 | no |
| tailscale_serve | true | no |

`/settings` renders each key with secret values masked as `••••`. `/set`
clears a key when no value is given.

## SQLite tables

- `bots(name, token, username, instructions, provider, model, greeting)`
- `memory(bot, key, value)`
- `kv(key, value)` — pending turns (`pending:<bot>:<mid>:<chat>`), greeted
  flags, misc.
- `reminders(id, bot, chat_id, when_spec, text, next_at, recurring, active)`

## Marker grammar

A line is a marker when (outside fenced code blocks) it starts with `:::` and
names a known verb: `remember`, `tell`, `spawn`, `backup`, `clear`,
`clearchat`, `reset`, `shutdown`, `restart`, `silent`, `remind`,
`remind_cancel`, `mcp_link`, `bot_new`, `pfp`, `split`. A marker normally
closes on the same line (`:::remember key = value:::`); wrapped lines are
joined until the closing `:::`, and a marker that is never closed is collected
up to the next blank line. Either way the marker is stripped from the visible
reply. `split` stays in the text and is turned into bubble boundaries by the
sender.

## Avatar

`pfp.blood` renders a deterministic 256×256 RGBA PNG (own zlib stored-block
encoder + CRC32) from the seed: mirrored 5×5 identicon clipped to a circle.
`:::pfp <seed>:::` uses the seed; `:::pfp:::` uses time-derived seed.

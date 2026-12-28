# 01 — Overview

Verity turns Telegram bots into AI teammates: each bot lives in a private DM
with the owner's Telegram account, and every incoming message runs through a
local agent harness (Agentastic Code Free over ACP by default) before the bot
replies. One machine, one owner — DMs from anyone else are ignored.

## Capabilities

- Named teammate bots with per-bot workspace folders, instructions, provider,
  model, and history.
- ACP agent harness (persistent session per bot lane), echo and `pi` providers.
- `:::` control markers for memory, reminders, MCP links, backups, splits,
  helpers, teammate handoffs, bot registration, avatars, restart/shutdown.
- Markdown history (latest + daily + weekly/monthly summaries), auto-compaction.
- Reminders (one-shot and recurring), unified across CLI and markers.
- MCP server registry with connect links.
- Voice-note transcription (ffmpeg + sherpa-onnx / whisper).
- SQLite state, TOML config with a settings registry and secret masking.
- Supervisor with crash limit and death reports.
- Webhooks and a Tailscale-gated browser surface (Blood replacement for the
  Rune/WinUI desktop clients).
- `verity death-watch` delivering death reports to the owner.

## Non-goals

- Multi-user / multi-tenant hosting.
- The Rune desktop GUI and WinUI host for the Blood port (replaced by the web
  surface).
- User-side MTProto (not ported).

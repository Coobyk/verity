# 07 — Behavior and edge cases

## Owner gating

Only messages from `owner_id` (private chat, non-bot sender) are processed.
With `owner_id` unset nothing is accepted.

## Burst coalescing (`turn_coord.blood`)

- Single message while idle → 0s delay.
- New message while generating (before sending) → cancels the generation and
  arms the quiet window; a later message resets the window.
- Quiet window: 5s; 10s when the owner is typing (MTProto signal only).
- `finish(cancelled)` requeues the interrupted batch in front of newer
  messages; order is preserved.
- Messages after `mark_sending` queue for the next turn without cancelling.

## ACP sessions

- One session per `(provider spec, bot)`; first turn sends the full system
  prompt, later turns only the new user text.
- Model/reasoning switches go through `session/set_config_option`; the model
  option is only used when advertised.
- A failed, cancelled, or timed-out turn aborts the child (poisons the
  session); the next turn starts fresh with full context.
- Idle timeout: `VERITY_TURN_TIMEOUT` seconds of total agent silence
  (default 900).

## Markers

- Fenced code blocks (``` or ~~~) are never interpreted.
- Malformed markers are dropped silently.
- `split` stays in the text and becomes bubble boundaries.
- `silent` suppresses an empty reply.

## Reply formatting

- `send_reply` splits on `:::split:::`, then splits each bubble to Telegram's
  4096 UTF-16-unit limit (fences closed/reopened), sends legacy Markdown, and
  falls back to plain text when Markdown is rejected.
- The rich-message endpoint is not on the default send path (observed
  `ok:true` without delivery in live testing).

## Voice

- Inputs: ogg, oga, opus, mp3, m4a, wav (case-insensitive).
- Normalized with ffmpeg to 16 kHz mono PCM WAV.
- Backend order: custom `voice_cmd` → sherpa-onnx (installed under
  `~/verity/models/voice`) → `whisper-cli` → `whisper` on PATH.
- Transcription is incoming-only.

## Errors

- Harness errors surface a `⚠️ turn failed — check the bridge logs` reply.
- Turn failures set the reaction to ⚠️; interruptions clear the reaction.
- A missing bot/owner prints a diagnostic and exits 1 in the CLI.

## Limits

- `:::spawn:::` helpers: max 3 (run sequentially in the Blood port).
- `:::tell:::` depth: max 2.
- History compaction keeps the recent 12 turns.

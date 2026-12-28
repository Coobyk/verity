# 10 — Parity test plan

Concrete checks for the Blood port. All checks are runnable in a sandbox.

## Automated (`blood test`, 34+ tests)

| Check | Test |
|---|---|
| settings registry roundtrip / clear to default | `settings registry…`, `settings clear…` |
| store bot lifecycle, kv, rename moves memory | `store bot lifecycle…`, `store rename bot…` |
| reminder parsing | `reminder time parsing` |
| history compaction | `history compaction…` |
| marker extraction (remember/tell/spawn/remind/…, fences) | `marker_parity_tests.blood`, `pfp marker…` |
| reply splitting (bubbles, UTF-16, fence reopen) | `reply splitting…` |
| webhooks | `webhook…` |
| MCP servers JSON | `mcp server json roundtrip` |
| ACP model splitting | `acp model splitting` |
| ACP session reuse (fake ACP peer) | `acp session persists across turns` |
| pfp PNG + determinism | `pfp renders…` |
| quick-prompt routing | `quick prompt routing…` |
| coordinator timing (5s/10s/requeue/sending) | `turn_coord_tests.blood` |
| echo bridge | `bridge web chat with echo provider` |
| supervisor restart backoff | `supervisor intentional restart…` |
| deathwatch report bot | `deathwatch ledger…` |

## End-to-end

1. Mock Telegram Bot API + `verity serve` with echo provider:
   two messages in one poll → single combined reply after the quiet window.
2. Fake `pi` sleeping 2s + timed mock: a second message mid-generation →
   first reply discarded, one combined reply, `reply_to` = newest id.
3. Fake ACP peer: initialize → session/new → prompt chunks → reused session
   on the second turn (one `session/new`, two `session/prompt`).
4. `verity web`: `/api/health` returns `{"ok": true}`.
5. Fresh sandbox: `blood pkg fetch`, check, test, build, `--version`, web
   health.

## Acceptance criteria

- All tests pass; the sandbox clean build passes.
- Known differences are recorded in `PARITY.md` and accepted.

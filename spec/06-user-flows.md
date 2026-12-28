# 06 — User flows

There is no GUI in the source; interfaces are CLI output, Telegram DMs, and
the web dashboard.

## 1. First run

`verity setup` → set `owner_id` → `verity bot new <name> <token>` (validates
with `getMe`) → `verity serve`. A DM to the bot starts a turn.

## 2. Bursty owner messages

The owner sends "one" and then "two" 1.2s later while the first turn is still
generating:

1. Poller pushes "one" → worker starts the turn immediately.
2. Poller receives "two" → coordinator arms the interrupt; the cancel flag is
   raised and the running ACP child is aborted (or its reply discarded).
3. The interrupted batch is requeued in front of "two".
4. After the 5s quiet window the worker runs one turn with "one\ntwo" and
   answers against the newest message id.

## 3. Slow turn

After 12s the bridge posts `⏳ working…` as a reply to the triggering message,
edits it every 20s with the elapsed seconds, then deletes it when the reply
is delivered.

## 4. Reminder

Owner: "remind me in 2 hours to call mom". The agent replies with
`:::remind 2h | call mom:::`; the bridge stores the reminder; `serve` fires it
when due (`⏰ reminder: call mom`).

## 5. Death report

Supervisor hits the 3-crash limit → writes `deaths/<stamp>.md` and DMs the
owner. `verity death-watch` also scans `deaths/` and sends any unsent reports
(Markdown body + document), recording them in the sent ledger.

## 6. Web surface

`verity web` → tailnet URL. The dashboard has Chat / Status / Settings tabs;
`POST /api/chat` runs a turn without sending to Telegram.

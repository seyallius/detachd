# Telegram compatibility

What Detachd relies on from the Telegram Bot API, and how far each statement is
established. The official Bot API is the target. Rasagram is a
Telegram-compatible endpoint used for live probes, not the architectural
target. **Verified** means observed on a live endpoint; **local** means covered
by automated tests with mock HTTP; **documented** means stated by the provider
and not tried.

## Delivery of the Markdown sample (Milestone 4)

Reported by the project owner for checkpoint 4 (branch head `da7e95c`), with the
same binary on both endpoints:

| Endpoint | auto | rich | html | plain |
|---|---|---|---|---|
| Official Telegram Bot API | delivered | delivered | delivered | delivered |
| Rasagram | delivered | delivered | delivered | delivered |

The formatting was checked by eye on both endpoints. The sample is one message in
every format. Automated checks: 297 Nextest tests passed on the same commit
(build, rustfmt and Clippy clean).

## Checkpoint 7: Rasagram end to end

Run by the owner at branch head `74ea8e2`, with Claude Code 2.1.207 and the mock
Anthropic API, through the real-provider mode of the verification harness. The
formatting test message and a real completion both reached Rasagram and were
visually confirmed in the client.

Official Telegram was not reachable from the owner's network at the time: requests
timed out with and without proxies. So no official end-to-end run was made at
checkpoint 7. The direct delivery in the table above is the official evidence.
Rasagram compatibility does not establish identical behaviour on the official API.

## Rasagram probe results

Observed on the test bot. These describe Rasagram, not the official API.

- An unknown rich block type returns HTTP 200 with `ok: false`, `error_code` 500
  and `Bad Request: rich block type "…" is not supported`. Detachd treats it as a
  formatting failure, so the next format is tried in `auto` mode.
- Raw Markdown sent to `sendRichMessage` returns `ok: false` with
  `rich_message html and markdown are not supported, use blocks`. Also a
  formatting failure.
- A valid rich blockquote returns `ok: true` with a `message_id`.
- A nonexistent method returns HTTP 404 with a plain-text body.
- 32,769 ASCII bytes of rich text returns 400 `MESSAGE_TOO_LONG`. Detachd sizes
  rich messages to 32,768 bytes, so this is a fallback case, not an expected
  path.
- Unclosed HTML tags, an unsupported HTML heading and unescaped HTML were all
  accepted with `ok: true`. No HTML parse rejection was observed, so none is
  assumed.
- Invalid credentials return HTTP 200 with `ok: false`, `error_code` 500 and
  `rpc error: code = Code(400) desc = TOKEN_INVALID`. Detachd classifies it as a
  pause, not a retry.

## Classification rules

- Telegram's standard reply envelope (`ok`, `result`, `error_code`,
  `description`, `parameters.retry_after`) is the baseline.
- Rasagram envelopes are narrow compatibility exceptions inside client error
  normalization. They do not change the message format or the delivery contract.

## Not verified

- Official Telegram end-to-end retest: a completion through the Claude hook,
  daemon and outbox to the official Bot API. Outstanding until connectivity is
  restored.
- Behaviour of official Telegram for a message whose every part is the `(empty)`
  placeholder. Not tested live.
- Rich message limits beyond the 32,768-byte and 500-object stand-ins used by
  Detachd. The object limit is conservative and unproven. Outstanding.
- Rate limiting on official Telegram. Only the `retry_after` handling is covered
  by mock tests.

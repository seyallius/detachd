# detachd
Detach from your terminal, not your workflow.

## Running the daemon

Run Detachd as your normal user; the daemon refuses to run as root.
The daemon commands need `XDG_RUNTIME_DIR`, which a normal login session sets.

```sh
detachd init              # create the data directory and database
detachd run               # foreground, or:
detachd service install   # register the systemd user service
detachd start
detachd status
detachd stop
detachd service remove    # keeps configuration and data
```

## Projects

Remote work is only ever allowed inside directories you register. A subdirectory
belongs to its most specific registered ancestor. These commands need a running
daemon. A directory that does not answer within 2 seconds, such as one on a dead
network mount, is shown as unavailable.

```sh
detachd project add [path] [--name <name>]   # defaults to the current directory
detachd project list
detachd project info <name>
detachd project which [path]                 # which project owns a directory
detachd project rename <name> <new-name>
detachd project disable <name>
detachd project enable <name>
detachd project remove <name>                # keeps the files
```

## Messaging

Messages go to your private chat with a Telegram bot, or a Telegram-compatible
service. Put the API address and your chat id in a `[telegram]` table in
`config.toml`, and the bot token in `telegram.token` beside it (owner-only,
mode `600`).

`format` chooses how messages are shown:

- `auto` (the default) sends rich blocks. If the service refuses that format
  for a message, the rest of that message is sent as HTML, then as plain text.
  The fallback holds from that point on, including after a later failure. The
  saved position records it, so a restored position keeps it.
- `rich`, `html` or `plain` use that format only. A refusal is reported, not
  retried in another format.

A long message is sent as several messages. Each message holds as much of the
text as fits its format: up to 32,768 bytes of rich blocks, or 4,096 bytes of
HTML or plain text. Nothing is cut short, and nothing already sent is sent
again. A paragraph that fits one message stays one paragraph, even when it is
long. A word, code line, list item or table cell larger than a message is cut
at character boundaries, or shown as text, rather than refused. A message is
refused only when the service cannot show it in any format. A message is never
sent blank: an empty quote or heading shows its marker (`>` or `#`), a part
with no visible text (such as blank code lines) shows `(empty)` in its format,
and a link with no label shows its destination.

A message whose structure is nested deeper than 16 levels of quotes and lists
is shown flat from that depth, with list numbers kept as text. Input nested
deeper than 64 levels is not read as structure at all: its lines are shown as
written. Neither case refuses the message, and no text is dropped.

Then check the setup and send one test message:

```sh
detachd notify test       # works without the daemon; not retried
```

The test message is a short Markdown sample: a heading, bold, italic, inline
code, a Rust code block, a nested list, a small table, a quote and Unicode
text. It fits one message in every format, so the chat shows how the chosen
format renders each of them.

## Claude Code

Detachd learns about your sessions from a hook it adds to your Claude Code user
settings, leaving everything else there as it was. A session is recorded after
a turn, if it was started inside an enabled project.

```sh
detachd hooks install     # safe to repeat; run again if detachd moves
detachd status            # hook state and the Claude Code found on PATH
detachd session list      # the most recently discovered sessions
detachd hooks remove
```

Remove the hook before deleting the `detachd` executable. See
[Claude Code integration](docs/claude-code.md) for what is and is not verified.

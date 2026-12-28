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
  for a message, the message is sent as HTML, then as plain text. The fallback
  holds for the rest of that message, including after a later failure.
- `rich`, `html` or `plain` use that format only. A refusal is reported, not
  retried in another format.

A long message is sent as several messages, each within the service's limits.
It is never cut short. A message that cannot be split, such as a single word
longer than a message, is refused with the reason.

Then check the setup and send one test message:

```sh
detachd notify test       # works without the daemon; not retried
```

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

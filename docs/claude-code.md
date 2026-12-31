# Claude Code integration

What Detachd relies on, and how far each statement is established. **Tested**
means observed with Claude Code 2.1.358 on Linux in disposable sessions against
a local mock of the model API; **documented** means stated at
<https://code.claude.com/docs/en/> and not tried. Anything that depends on a
real model is not covered. Other versions are covered only as far as
[the check below](#checking-a-claude-code-version) goes.

## How it works

- `detachd hooks install` adds one `Stop` hook to the user settings
  (`$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`):
  `'<detachd>' hook claude || exit 1 # detachd-managed`, with a 10 s timeout.
  The marker is how `hooks remove` finds it. Other settings are preserved, in
  their order; the file is reformatted with two-space indentation.
- After each turn the hook sends the daemon the session id, the directory the
  session started in (`CLAUDE_PROJECT_DIR`) and the current one (`cwd`). It also
  sends the reply text from `last_assistant_message` and the number of
  `background_tasks` when they are present. A value of another shape is left
  out, and the session is still recorded.
- The session is recorded if it started in an enabled project and is not working
  inside a disabled one. Detachd keeps its own id beside Claude's.
- The hook prints nothing on standard output, never exits 2, and waits at most
  3 s per step for the daemon. A normal skip, such as a muted or unauthorized
  project, is silent with exit 0. With no daemon it is silent unless
  notifications are configured. Then it prints one sanitized line on standard
  error and exits 1, so the loss is visible in Claude Code's hook output. An
  unconfigured install stays quiet.
- Both directories are resolved on disk. If either cannot be, for instance
  because the agent deleted the one it was in, nothing is recorded and Claude
  Code shows a hook error (exit 1).
- On a stalled filesystem the two checks can take up to 4 s, longer than the
  hook waits: it reports the daemon as unresponsive although the daemon may
  still finish.

Only `Stop` is hooked. `SessionStart` fires for sessions that never have a turn,
which would pin their projects (a project with sessions cannot be removed), and
`SessionEnd` fires even for a session id that does not exist.

## Contracts

| Behaviour | Status |
|---|---|
| `Stop` payload has `session_id`, `cwd`, `hook_event_name`, `last_assistant_message` | tested, documented |
| `CLAUDE_PROJECT_DIR` is the starting directory, symlinks resolved, not the git root, unmoved by `cd` and `/cd` | tested; "starting directory" documented |
| `cwd` follows `cd` and `/cd` | tested, documented |
| Exit status 2 from a `Stop` hook makes Claude continue | tested, documented |
| Exit status 1 or a missing executable does not block | tested, documented |
| A synchronous hook holds Claude until it ends or times out | tested, documented |
| `-p` runs user hooks; `--bare` skips them and is announced as a future default for `-p` | hooks under `-p` tested; `--bare` documented |
| An interrupted turn fires no `Stop` | tested once, documented |
| `claude --version` prints `X.Y.Z (Claude Code)` | tested |

## Checking a Claude Code version

```sh
cargo build --release
python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd
python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd --interactive
```

Every line of output is tagged with what it verifies:

- `[mock-model]`: the installed `claude`, against a mock Anthropic API with a dummy
  key. Covers the hook, sessions and, with `--old-detachd`, older-daemon checks.
- `[mock-provider]`: the real Detachd, against a loopback mock Telegram Bot API.
  Covers delivery, session identity, preferences, authorization, downtime, queue
  recovery across a crash, sender health and oversized replies.
- `[real-provider]`: the real Detachd, against a Telegram-compatible service you
  choose. Opt-in, described below. Not automated.

Real-model verification (the real Anthropic API) is deferred to Milestone 6. The
checks here never consume Anthropic credits.

Every scratch instance runs in its own `/tmp` directory with its own Claude config,
Detachd databases and runtime directory, and your Claude settings are compared
before and after. Run it as a normal user.

Negative notification checks (nothing is sent for a muted, disabled or lost
completion) end with a control completion in an enabled project, and they check
that only the control was sent. Claude runs its turns one after another, and each
hook exits only after the daemon has answered it, so the control's delivery shows
the earlier requests were processed.

Every notification scenario first waits for the sender to report `connected` to the
mock bot and chat. If it does not, the harness prints the sender status, the methods
it received and the tail of the daemon log (token redacted), and skips the scenarios
that depend on delivery. A "nothing was sent" result means nothing without that
connection. Claude's stdout goes to a file in the scratch directory; a line that is
not valid JSON is reported with its position, and the raw output is kept there.

Milestone 3's checks passed with 2.1.207 and 2.1.358 on an earlier harness; the
interactive form was tried with 2.1.207 only.

Checkpoint 7 ran the notification and older-daemon scenarios. The owner's full
automated harness passed, and the older-daemon checks against `6a0523c` passed in
both directions. The real-provider run against Rasagram used Claude Code 2.1.207 and
the mock Anthropic API. Official Telegram was not reachable for that run. Real-model
verification remains Milestone 6.

### Older-daemon compatibility

Build the pre-checkpoint-6 baseline in its own worktree, which leaves your current
branch alone:

```sh
git worktree add /tmp/detachd-pre6 6a0523c
(cd /tmp/detachd-pre6 && cargo build --release)
python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd \
    --old-detachd /tmp/detachd-pre6/target/release/detachd
```

It checks both directions: the new hook against the old daemon (record-only, with a
diagnostic when messaging is configured), and the old hook against the new daemon
(the session is recorded and nothing is sent). Each side has its own databases, and
the older binary never opens a database the new one migrated.

### Real providers

```sh
python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd \
    --real-provider ~/detachd-test/detachd --label official
```

The directory must be named `detachd` and hold `config.toml` and `telegram.token`,
a dedicated test bot and chat. Preflight checks only names and entry types, with
`lstat`. A symbolic link for either file is refused, and no file is opened. The script
then never copies or changes those files and never prints a token. Detachd reads the
directory in place, through `XDG_CONFIG_HOME`, and writes nothing to it. The
directory's entries (inode, size, times, mode) are compared before and after.

The script needs a terminal and asks you to type `SEND`. It then sends exactly two
messages: one `notify test` message and one completion from a mock session.

- The `notify test` exit status must be 0.
- The completion must reach `connected; 0 pending, 0 held, 0 failed`.
- After the daemon has stopped, the script reads a copy of its database, with the
  write-ahead log, read-only. It checks that the outbox holds exactly one row, that
  it belongs to the completion's session and is `delivered`, and that its provider
  message is mapped to that session.

The same scenario also runs in the automated mock-provider checks, against the loopback
mock, so the acknowledgment path is exercised before any real run. Real runs set no proxy
variables. Detachd applies `no_proxy()` only to `http://`
endpoints, so a dead proxy would break every `https://` provider. Automated runs keep
the dead proxy.

The daemon gets SIGTERM and 10 seconds to exit with status 0. If it has not exited, it
gets SIGKILL. Any other outcome is a recorded failure, and so is a daemon that exits with
another status. Only the daemon this script started is stopped. A cleanup failure is
reported and counted, but it never replaces the result of the run.

Every scratch directory is owner-only. A failed run keeps its directory, with a warning:
it can hold your chat id, message text and the daemon log. Delete it when you have
finished, with the exact `rm -rf` command the script prints. The script never deletes
by wildcard.

Checkpoint 7 used this mode against Rasagram. The official endpoint was unreachable
from the owner's network, so it was not run there. Confirm the two messages in the chat
yourself. Run it only on your own machine.

Interactive first-run onboarding quits unless `api.anthropic.com` is reachable,
even with another base URL, so the check marks its scratch config as onboarded.

## For later milestones

None of this is used yet.

| Behaviour | Status |
|---|---|
| `-p --output-format json` returns `session_id`, `result`, `is_error`, `permission_denials` | tested, documented |
| An API error under `-p` exits 1 with `is_error: true` while `subtype` stays `success` | tested |
| `--session-id <uuid>` picks the id; reusing it without `--resume` fails | tested |
| `--resume` keeps the id; `--fork-session` and `/clear` make a new one | tested, documented |
| `--resume` from another directory | **depends on the version**: 2.1.358 finds the session and runs where it was launched; 2.1.207 fails with `No conversation found`. **Detachd must launch in the recorded directory** |
| Two processes may resume one session at once; nothing locks it | tested; the docs warn that messages can be lost |
| `claude agents --json` lists live sessions with `busy`, `idle` or `waiting` | tested; that it includes `-p` sessions is undocumented |
| Under `-p`, a tool call needing approval is denied, and the run still exits 0 | tested, documented |
| `Interrupt` fires on Escape and on a declined permission prompt | tested, documented |
| `StopFailure` fired for an API error interactively but not under `-p` | tested; so headless failures must be read from the exit status and `is_error` |

Observed with Claude Code 2.1.358 against a localhost mock model (dummy key, scratch
config), which the managed-run design relies on:

- `-p --output-format json --permission-mode dontAsk --permission-prompts none --tools ... --allowedTools ...` runs and exits 0 with `session_id`, `result`, `subtype`, `is_error` and `permission_denials`.
- `--session-id <uuid>` on an existing id exits 1 with empty stdout and `Error: Session ID ... is already in use.` on stderr.
- `--resume <uuid>` on an unknown id exits 1 with `No conversation found with session ID` on stderr.
- `claude agents --json` prints `[]` after a headless run has finished. A busy session's entry, with `sessionId` and `status`, was observed in an earlier interactive check.
- `--tools` limits only built-in tools. MCP tools from settings are not limited by it.
- `--strict-mcp-config` stops both the project's `.mcp.json` and the user-scope servers from starting. Without it, both started in the mock runs. Managed runs pass it.
- Not checked: MCP servers bundled with an installed plugin. They may still start under the flag.

## Unresolved

The first two must be settled before remote execution is enabled.

- **Native activity.** `agents --json` is the only signal found. Its empty
  listing after a finished headless run is observed, but a real long-running
  session is not yet, and the check holds a session on any listing of it. Milestone 5
  implements that check, fail-closed, pending the owner's local verification.
- **Unattended permissions.** Managed runs use the `edit` profile by default
  (explicit ceilings, `dontAsk`, no bypass). Managed runs pass
  `--strict-mcp-config`, so MCP servers do not add tools, except plugin-bundled
  ones, which are not yet checked. A real denied tool call is not yet observed.
- **Real model.** Everything here was run against a mock API.
- **Lost events.** Decided in Milestone 4: completions are not buffered in an
  offline spool. A turn that ends while the daemon is down, or whose hook cannot
  reach it in time, is not queued, and the hook reports it as described above.
  The next turn that reaches the daemon records the session again. A spool would
  need its own durability, replay and deduplication rules, which the outbox does
  not provide for events that are not yet authorized.
- **Interactive payloads** were observed less than headless ones, and the
  fixtures are headless only (see `tests/fixtures/claude/README.md`).
- **Daemon and `claude`.** `status` and `hooks install` look for `claude` on the
  shell's `PATH`; the systemd service has its own, which Milestone 5 must handle.

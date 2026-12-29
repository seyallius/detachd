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

It runs the installed `claude` against a mock API with a dummy key, in a scratch
`/tmp` directory holding its own Claude config and Detachd state, and compares
your Claude settings before and after. Run it as a normal user. It passed with
2.1.207 and 2.1.358; the interactive form was tried with 2.1.207 only. On
2026-12-28 both forms also passed on a second Linux machine with 2.1.207,
including an interactive resume with several turns.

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

## Unresolved

The first two must be settled before remote execution is enabled.

- **Native activity.** `agents --json` is the only signal found. It was not
  tried against a real long-running session, and whether it is reliable enough
  to hold back a remote prompt is for Milestone 5.
- **Unattended permissions.** Which tools a remote run may use (`--allowedTools`,
  permission mode) is a Milestone 5 decision. Detachd changes nothing today.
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

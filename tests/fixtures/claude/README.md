# Claude Code fixtures

Hook payloads (`*.json`) as Claude Code **2.1.358** wrote them to a hook's
standard input on Linux, captured on 2026-12-27 from disposable sessions.

| File | Captured |
|---|---|
| `session-start.json` | a new `claude -p` session |
| `stop.json` | the end of that session's turn |
| `session-end.json` | that process exiting |
| `stop-after-cd.json` | a turn whose Bash tool ran `cd sub` |

`bin/claude` is **not** Claude Code: a stand-in that only answers `--version`.

## Limitations

- The model API was a local mock, so ids, model names and reply text are what
  Claude Code did with scripted answers, not with a real model.
- Paths were rewritten to `/home/owner`. No other field was changed.
- Only headless (`-p`) payloads are here. Interactive sessions may differ.
- One version. Fields may change between releases; Detachd reads only
  `hook_event_name`, `session_id` and `cwd`.

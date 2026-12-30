#!/usr/bin/env python3
"""Check the Claude Code integration and Detachd's notifications.

Three kinds of verification, each labelled in the output:

  [mock-model]     the real `claude` against a mock Anthropic API (automated).
  [mock-provider]  the real Detachd against a loopback mock Telegram Bot API (automated).
  [real-provider]  the real Detachd against the Telegram-compatible service named by a
                   configuration you supply. Opt-in and confirmed; sends two messages.

    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd
    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd \\
        --old-detachd /tmp/detachd-pre6/target/release/detachd
    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd --interactive
    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd \\
        --real-provider ~/detachd-test/detachd --label official

Everything (home, Claude config, Detachd runtime, config and data, projects) is
created under a fresh /tmp directory and deleted afterwards. The API key is a
dummy and the only reachable API is a mock on 127.0.0.1. Your own Claude
settings are compared before and after. Exit status 0 means every check passed.

The real-provider mode reads your configuration directory but never opens, copies
or changes its files, and it never prints a token. Run it only on your own machine.
"""

import argparse
import hashlib
import html
import json
import os
import re
import shlex
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPLY = "Hello from the mock."
# A prompt containing a key makes the mock ask Claude to run the command.
COMMANDS = {"mock:cd-sub": "cd sub && pwd", "mock:cd-private": "cd private && pwd"}
# About 3.1 MB: above the 2 MiB notification limit, below the 4 MiB request limit.
BIG_REPLY = "\n".join(f"line {i:07d} " + "x" * 40 for i in range(58000))
# A dummy token. Only the mock accepts it; it is never printed.
TOKEN = "123456:mock-token-not-real"
# The bot id the token names. Like the real API, the mock's getMe must report this id:
# Detachd refuses a bot whose reported id differs from the token's.
BOT_ID = int(TOKEN.split(":")[0])


class MockApi(BaseHTTPRequestHandler):
    """Just enough of the Messages API for Claude Code to complete a turn."""

    requests = 0

    def log_message(self, *args):
        pass

    def send_json(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.send_json(200, {})

    do_HEAD = do_GET

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        if "count_tokens" in self.path:
            return self.send_json(200, {"input_tokens": 10})
        if "/v1/messages" not in self.path:
            return self.send_json(200, {})
        MockApi.requests += 1

        block, delta, stop = self.answer(body)
        message = {
            "id": f"msg_{time.time_ns()}",
            "type": "message",
            "role": "assistant",
            "model": body.get("model", "mock"),
            "content": [],
            "stop_reason": None,
            "stop_sequence": None,
            "usage": {"input_tokens": 1, "output_tokens": 1},
        }
        if not body.get("stream"):
            if "input" in block:
                full = dict(block, input=json.loads(delta["partial_json"]))
            else:
                full = dict(block, text=delta["text"])
            return self.send_json(200, dict(message, content=[full], stop_reason=stop))
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for event in [
            {"type": "message_start", "message": message},
            {"type": "content_block_start", "index": 0, "content_block": block},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {
                "type": "message_delta",
                "delta": {"stop_reason": stop, "stop_sequence": None},
                "usage": {"output_tokens": 5},
            },
            {"type": "message_stop"},
        ]:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())
        self.wfile.flush()

    def answer(self, body):
        """A tool call if the latest prompt asks for one, otherwise a fixed reply."""
        users = [m["content"] for m in body.get("messages", []) if m["role"] == "user"]
        last = users[-1] if users else ""
        blocks = last if isinstance(last, list) else [{"type": "text", "text": last}]
        answered = any(b.get("type") == "tool_result" for b in blocks)
        # Injected reminders quote all sorts of text.
        prompt = " ".join(
            b.get("text", "")
            for b in blocks
            if not b.get("text", "").startswith("<system-reminder>")
        )
        can_run = any(t.get("name") == "Bash" for t in body.get("tools", []))
        for marker, command in COMMANDS.items():
            if marker in prompt and can_run and not answered:
                call = {"command": command, "description": "change directory"}
                return (
                    {"type": "tool_use", "id": f"toolu_{time.time_ns()}", "name": "Bash",
                     "input": {}},
                    {"type": "input_json_delta", "partial_json": json.dumps(call)},
                    "tool_use",
                )
        text = BIG_REPLY if "mock:big" in prompt else REPLY
        return {"type": "text", "text": ""}, {"type": "text_delta", "text": text}, "end_turn"


class TelegramHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length)
        try:
            body = json.loads(raw or b"{}")
        except ValueError:
            # Recorded as malformed rather than hidden: the check that reads it fails.
            self.server.record("(body is not JSON)")
            body = {}
        prefix = f"/bot{TOKEN}/"
        if not self.path.startswith(prefix):
            # A request for another token, or a path Detachd should not use.
            self.server.record("(unexpected token or path)")
            code, payload = 401, {"ok": False, "error_code": 401, "description": "Unauthorized"}
        else:
            method = self.path[len(prefix):]
            self.server.record(method)
            if method == "sendMessage":
                code, payload = self.server.answer_send(body)
            elif method == "getMe":
                code, payload = 200, {"ok": True, "result": {"id": BOT_ID, "is_bot": True}}
            elif method == "getChat":
                code, payload = 200, {"ok": True, "result": {"id": 42, "type": "private"}}
            else:
                code, payload = 404, {"ok": False, "error_code": 404, "description": "Not Found"}
        data = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class TelegramMock(ThreadingHTTPServer):
    """A loopback Telegram Bot API. Each sendMessage is recorded with its status.

    `default` is the status for every send. 200 is accepted; 429 is a known rejection
    (Telegram throttled the send, so nothing was sent); 401 is a refused token."""

    daemon_threads = True
    allow_reuse_address = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), TelegramHandler)
        self.lock = threading.Lock()
        self.default = 200
        self.sends = []
        self.calls = []  # every method name requested, including refused ones
        self.next_id = 100

    def record(self, method):
        with self.lock:
            self.calls.append(method)

    def answer_send(self, body):
        with self.lock:
            status = self.default
            self.sends.append((status, body))
            if status == 200:
                self.next_id += 1
                return 200, {"ok": True, "result": {"message_id": self.next_id}}
            if status == 429:
                return 429, {"ok": False, "error_code": 429,
                             "description": "Too Many Requests: retry after 1",
                             "parameters": {"retry_after": 1}}
            return status, {"ok": False, "error_code": status, "description": "Unauthorized"}

    def accepted(self):
        with self.lock:
            return [body for status, body in self.sends if status == 200]

    def rejected(self):
        with self.lock:
            return sum(1 for status, _ in self.sends if status != 200)


failures = []


def check(label, passed, detail=""):
    print(f"{'ok  ' if passed else 'FAIL'}  {label}")
    if not passed:
        failures.append(label)
        if detail != "":
            print(f"      got: {str(detail)[-800:]}")


def wait_until(probe, timeout=30.0):
    """Polls `probe` until it is true. Returns whether it became true in time."""
    deadline = time.monotonic() + timeout
    while True:
        if probe():
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.1)


class Lab:
    """The scratch directories, environment and daemon."""

    def __init__(self, detachd, claude, port, hooks_detachd=None, real_provider=False):
        # Under /tmp whatever TMPDIR says: a Unix socket path must stay short.
        self.root = Path(tempfile.mkdtemp(prefix="detachd-verify-", dir="/tmp")).resolve()
        # mkdtemp makes the root 0700; main() sets umask 077, so every directory and file
        # below is owner-only too. Checked here rather than assumed.
        if self.root.stat().st_mode & 0o077:
            raise RuntimeError(f"the scratch directory is not owner-only: {self.root}")
        for name in ["home", "claude", "data", "config", "bin", "work/app/sub",
                     "work/app/private", "work/other"]:
            (self.root / name).mkdir(parents=True, exist_ok=True, mode=0o700)
        (self.root / "run").mkdir(mode=0o700)
        (self.root / "bin/claude").symlink_to(claude)
        self.detachd = detachd
        # The binary that writes the hook into the settings. Usually the same one.
        self.hooks_bin = hooks_detachd or detachd
        self.claude = str(self.root / "bin/claude")
        self.app = self.root / "work/app"
        self.settings = self.root / "claude/settings.json"
        self.observed = self.root / "observed.jsonl"
        self.log = self.root / "daemon.log"
        self.daemon = None
        self.stopped = None  # how the daemon stopped, set by stop_daemon
        self.completion_native = None  # Claude's session id for the completion, set by a scenario
        url = f"http://127.0.0.1:{port}"
        # Built from nothing, so no setting, proxy or credential of yours leaks in.
        self.env = {
            "PATH": f"{self.root / 'bin'}:{os.environ.get('PATH', '/usr/bin:/bin')}",
            "HOME": str(self.root / "home"),
            "TERM": os.environ.get("TERM", "xterm-256color"),
            "LANG": os.environ.get("LANG", "C.UTF-8"),
            "CLAUDE_CONFIG_DIR": str(self.root / "claude"),
            "XDG_RUNTIME_DIR": str(self.root / "run"),
            "XDG_DATA_HOME": str(self.root / "data"),
            "XDG_CONFIG_HOME": str(self.root / "config"),
            "ANTHROPIC_BASE_URL": url,
            "ANTHROPIC_API_KEY": "sk-ant-mock-000",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_AUTOUPDATER": "1",
            "DISABLE_TELEMETRY": "1",
        }
        if not real_provider:
            # Automated runs: anything that is not the mock goes to a closed port.
            # Real runs set no proxy at all. Detachd applies no_proxy() only to http://
            # endpoints, so a dead proxy would break every https:// provider.
            dead = "http://127.0.0.1:9"
            self.env.update({
                "HTTP_PROXY": dead, "HTTPS_PROXY": dead,
                "http_proxy": dead, "https_proxy": dead,
                "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
            })

    def run(self, args, cwd=None):
        return subprocess.run(
            args, cwd=cwd or self.app, env=self.env, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=120,
        )

    def detach(self, *args):
        return self.run([self.detachd, *args])

    def must(self, *args):
        done = self.detach(*args)
        if done.returncode != 0:
            raise RuntimeError(f"detachd {' '.join(args)}: {done.stderr.strip()}")
        return done.stdout

    def hooks(self, *args):
        done = self.run([self.hooks_bin, "hooks", *args])
        if done.returncode != 0:
            raise RuntimeError(f"detachd hooks {' '.join(args)}: {done.stderr.strip()}")
        return done.stdout

    def use_config_dir(self, config_dir):
        """Real-provider mode: Detachd reads the configuration you supply, in place."""
        self.env["XDG_CONFIG_HOME"] = str(config_dir.parent)

    def configure_telegram(self, mock, write_token=True):
        """Points Detachd's Telegram settings at the loopback mock. The token is a dummy
        that only the mock accepts, written mode 0600 as Detachd requires."""
        config_dir = self.root / "config/detachd"
        config_dir.mkdir(parents=True, exist_ok=True)
        (config_dir / "config.toml").write_text(
            f'[telegram]\napi_url = "http://127.0.0.1:{mock.server_address[1]}"\n'
            'chat_id = 42\nformat = "html"\n'
        )
        if write_token:
            fd = os.open(config_dir / "telegram.token", os.O_WRONLY | os.O_CREAT | os.O_TRUNC,
                         0o600)
            os.write(fd, (TOKEN + "\n").encode())
            os.close(fd)

    def start_daemon(self):
        with open(self.log, "a") as log:
            self.daemon = subprocess.Popen(
                [self.detachd, "run"], env=self.env, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log,
            )
        deadline = time.monotonic() + 10
        while self.detach("session", "list").returncode != 0:
            if time.monotonic() > deadline or self.daemon.poll() is not None:
                raise RuntimeError(f"the daemon did not start:\n{self.log.read_text()}")
            time.sleep(0.05)

    def stop_daemon(self, grace=10, kill_wait=5):
        """Stops the scratch daemon this script started. SIGTERM first, so the daemon can
        shut down cleanly; SIGKILL only if it has not exited within `grace` seconds.
        Returns "graceful" (exit status 0 after SIGTERM), "killed", "exited with N" or
        "not running". Only `self.daemon` is touched. Anything but the first and last is
        a failure, which the caller records."""
        if not self.daemon or self.daemon.poll() is not None:
            return "not running"
        self.daemon.terminate()
        try:
            status = self.daemon.wait(timeout=grace)
            return "graceful" if status == 0 else f"exited with {status}"
        except subprocess.TimeoutExpired:
            self.daemon.kill()
        try:
            self.daemon.wait(timeout=kill_wait)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"the scratch daemon (pid {self.daemon.pid}) survived SIGKILL")
        return "killed"

    def kill_daemon(self):
        """Stops the daemon with no chance to clean up, as a crash would."""
        if self.daemon and self.daemon.poll() is None:
            self.daemon.kill()
            self.daemon.wait(timeout=10)

    def sessions(self):
        """(detachd id, project, claude:<native id>, directory) per recorded session."""
        lines = self.must("session", "list").splitlines()
        if lines and lines[0].startswith("No sessions yet."):
            return []
        return [tuple(line.split("  ")) for line in lines]

    def observations(self):
        if not self.observed.exists():
            return []
        return [json.loads(line) for line in self.observed.read_text().splitlines()]

    def setup(self, version):
        # A Stop hook standing in for one of your own. It records what Claude
        # sends, and installing and removing Detachd's hook must preserve it.
        observer = self.root / "observer.py"
        observer.write_text(
            "import json, os, sys\n"
            "payload = json.load(sys.stdin)\n"
            "payload['project_dir'] = os.environ.get('CLAUDE_PROJECT_DIR')\n"
            "with open(sys.argv[1], 'a') as log:\n"
            "    log.write(json.dumps(payload) + '\\n')\n"
        )
        line = shlex.join([sys.executable, "-I", str(observer), str(self.observed)])
        hooks = {"Stop": [{"hooks": [{"type": "command", "command": line}]}]}
        self.original = {"hooks": hooks}
        self.settings.write_text(json.dumps(self.original, indent=2) + "\n")

        self.start_daemon()
        self.must("project", "add", str(self.app), "--name", "app")
        self.must("project", "add", str(self.app / "private"), "--name", "private")
        self.must("project", "disable", "private")

        installed = self.hooks("install")
        check("hooks install reports success", "Installed the Claude Code hook" in installed,
              installed)
        check("detachd finds and recognises this claude",
              f"Claude:   {version.split()[0]} " in installed, installed)
        check("hooks install is repeatable", "already installed" in self.hooks("install"))
        text = self.settings.read_text()
        check("the existing hook is preserved and Detachd's added once",
              "observer.py" in text and text.count("# detachd-managed") == 1, text)
        # The hook embeds the path of the binary that installed it, and status reports the
        # hook "out of date" to any other binary (settings.rs, HookState::Outdated). So
        # each binary is checked against that contract. Nothing is reinstalled, so a
        # mixed-binary run keeps the hook the other binary wrote.
        own = self.run([self.hooks_bin, "status"]).stdout
        check("status from the binary that installed the hook shows it installed",
              "Hooks:    installed" in own, own)
        status = self.detach("status").stdout
        if Path(self.hooks_bin).resolve() == Path(self.detachd).resolve():
            check("status shows the hook installed", "Hooks:    installed" in status, status)
        else:
            check("status from the other binary reports the hook out of date",
                  "Hooks:    out of date" in status, status)

    def teardown_hooks(self):
        self.hooks("remove")
        check("hooks remove restores the original settings",
              json.loads(self.settings.read_text()) == self.original, self.settings.read_text())


def headless(lab, prompt, cwd, resume=None, allow_bash=False):
    """Runs `claude -p`. Returns the process, its parsed events, its result event, and a
    list describing each malformed line (where it is, its length, the JSON error and
    whether it was the last line). Malformed lines are reported by a failed check, never
    dropped. Every run's raw output is kept in the scratch directory."""
    args = [lab.claude, "-p", prompt, "--output-format", "stream-json", "--verbose",
            "--include-hook-events"]
    if resume:
        args += ["--resume", resume]
    if allow_bash:
        args += ["--allowedTools", "Bash"]
    # stdout goes to a file, not a pipe, so that nothing between Claude and this script
    # can cut a line. The file is kept in the scratch directory for diagnosis.
    count = len(list(lab.root.glob("claude-output-*.txt"))) + 1
    saved = lab.root / f"claude-output-{count}.txt"
    with open(saved, "w", encoding="utf-8") as out:
        done = subprocess.run(
            args, cwd=cwd or lab.app, env=lab.env, stdin=subprocess.DEVNULL, stdout=out,
            stderr=subprocess.PIPE, text=True, timeout=120,
        )
    text = saved.read_text(encoding="utf-8", errors="replace")
    lines = text.split("\n")  # JSON Lines end at LF only; splitlines() also breaks at U+2028
    events, malformed = [], []
    for number, line in enumerate(lines, 1):
        if not line.startswith("{"):
            continue
        try:
            events.append(json.loads(line))
        except ValueError as error:
            malformed.append({
                "line": number, "of": len(lines), "length": len(line),
                "error": error.msg, "position": error.pos,
                "last_line": number == len(lines), "ends_with_lf": text.endswith("\n"),
                "output_bytes": len(text.encode("utf-8")),
            })
    if malformed:
        malformed.append({"raw output saved to": str(saved)})
    result = next((e for e in events if e.get("type") == "result"), {})
    return done, events, result, malformed


def turn_full(lab, label, prompt, cwd, resume=None, allow_bash=False, detachd_exit=0):
    """One headless turn that must work. Returns the native session id, what your hook
    saw as (CLAUDE_PROJECT_DIR, cwd), and both Stop hooks' results. Detachd's hook must
    exit `detachd_exit`: 0 for a quiet turn, 1 for a diagnostic. Never 2."""
    before = len(lab.observations())
    done, events, result, malformed = headless(lab, prompt, cwd, resume, allow_bash)
    hooks = [e for e in events
             if e.get("subtype") == "hook_response" and e.get("hook_event") == "Stop"]

    print(f"\n-- {label}")
    check("claude completed the turn", done.returncode == 0 and result.get("is_error") is False,
          done.stderr or done.stdout)
    check("every output line that starts with { is valid JSON", not malformed, malformed)
    expected = sorted([0, detachd_exit])
    if detachd_exit == 0:
        exit_label = "both Stop hooks ran (yours and Detachd's): exit 0, no output"
    else:
        exit_label = f"both Stop hooks ran: yours exit 0, Detachd's exit {detachd_exit}"
    check(exit_label,
          len(hooks) == 2 and sorted(h.get("exit_code") for h in hooks) == expected
          and all(not h.get("stdout") for h in hooks),
          [(h.get("exit_code"), h.get("stdout"), h.get("stderr")) for h in hooks])
    new = lab.observations()[before:]
    seen = (new[0].get("project_dir"), new[0].get("cwd")) if len(new) == 1 else None
    return result.get("session_id"), seen, hooks


def turn(lab, label, prompt, cwd, resume=None, allow_bash=False):
    """One headless turn that must work. Returns the native session id and what
    your hook saw: (CLAUDE_PROJECT_DIR, cwd)."""
    native, seen, _ = turn_full(lab, label, prompt, cwd, resume, allow_bash)
    return native, seen


def automated(lab):
    app, sub, private = lab.app, lab.app / "sub", lab.app / "private"
    other = lab.root / "work/other"

    native, seen = turn(lab, "new session in an enabled project", "hello", app)
    check("CLAUDE_PROJECT_DIR and cwd are the project", seen == (str(app), str(app)), seen)
    rows = lab.sessions()
    check("one session is recorded",
          len(rows) == 1 and rows[0][1:] == ("app", f"claude:{native}", str(app)), rows)
    if len(rows) != 1:
        return
    ours = rows[0][0]

    again, _ = turn(lab, "resume it", "again", app, resume=native)
    check("Claude kept the session id", again == native, again)
    check("still exactly that one record", lab.sessions() == rows, lab.sessions())

    # An unchanged record does not show that the resumed turn was delivered. So
    # let a session's first turn go unheard, and see a resumed turn record it.
    lab.stop_daemon()
    unheard, _ = turn(lab, "a new session while the daemon is stopped", "hello", app)
    lab.start_daemon()
    check("nothing was recorded for it", lab.sessions() == rows, lab.sessions())
    again, _ = turn(lab, "resume it with the daemon running", "again", app, resume=unheard)
    check("Claude kept the session id", again == unheard, again)
    found = lab.sessions()
    check("the resumed turn recorded it, beside the first",
          len(found) == 2 and found[0][1:] == ("app", f"claude:{unheard}", str(app))
          and found[1] == rows[0], found)
    turn(lab, "resume it once more", "more", app, resume=unheard)
    check("no duplicate", lab.sessions() == found, lab.sessions())
    rows = found

    # Newer versions can resume from elsewhere; 2.1.207 cannot. Either is fine.
    print("\n-- probe: resume the first session from a subdirectory")
    done, _, result, _ = headless(lab, "from sub", sub, resume=native)
    if done.returncode == 0 and result.get("is_error") is False:
        print("note  this claude can resume from another directory")
        expected = [(ours, "app", f"claude:{native}", str(sub))]
        check("the same record now has the new directory",
              [r for r in lab.sessions() if r[0] == ours] == expected, lab.sessions())
        rows = lab.sessions()
        check("no record was added", len(rows) == 2, rows)
    else:
        print("note  this claude resumes only from the session's own directory")
        check("the records are unchanged", lab.sessions() == rows, lab.sessions())

    second, seen = turn(lab, "a new session whose Bash tool runs `cd sub`", "mock:cd-sub", app,
                        allow_bash=True)
    check("cwd follows `cd`, CLAUDE_PROJECT_DIR does not", seen == (str(app), str(sub)), seen)
    rows = lab.sessions()
    check("a third record, with the starting directory",
          len(rows) == 3 and rows[0][1:] == ("app", f"claude:{second}", str(app)), rows)

    turn(lab, "a session in a disabled nested project", "hello", private)
    check("not recorded", lab.sessions() == rows, lab.sessions())

    turn(lab, "a session outside every project", "hello", other)
    check("not recorded", lab.sessions() == rows, lab.sessions())

    _, seen = turn(lab, "a session that runs `cd` into the disabled project",
                   "mock:cd-private", app, allow_bash=True)
    check("cwd is in the disabled project", seen == (str(app), str(private)), seen)
    check("not recorded", lab.sessions() == rows, lab.sessions())

    print("\n-- with sessions recorded")
    refused = lab.detach("project", "remove", "app")
    check("project remove is refused",
          refused.returncode != 0 and "recorded sessions" in refused.stderr, refused.stderr)

    lab.stop_daemon()
    turn(lab, "daemon stopped", "hello", app)
    lab.start_daemon()
    check("after a restart the records are unchanged", lab.sessions() == rows, lab.sessions())


def milestone_three(lab):
    """The milestone 3 checks, with messaging not configured: nothing is sent."""
    automated(lab)
    check("status says messaging is not configured",
          "not configured; nothing is sent" in delivery_line(lab), delivery_line(lab))


def delivery_line(lab):
    for line in lab.detach("status").stdout.splitlines():
        if line.startswith("Delivery:"):
            return line
    return ""


def plain(message):
    """The text of a sent message, without its HTML markup."""
    return html.unescape(re.sub(r"<[^>]+>", "", message.get("text", "")))


def header_session(message):
    match = re.match(r"Claude Code · project app · session (\S+)\n\n", plain(message))
    return match.group(1) if match else None


def sent_exactly(tg, count):
    """Waits for `count` accepted messages, then reports whether there are exactly that many."""
    wait_until(lambda: len(tg.accepted()) >= count)
    return len(tg.accepted()) == count


def control(lab, tg, expected):
    """Ends a negative check: a completion in an enabled project, waited for.

    Claude runs its turns one after another, and each hook exits only after the daemon
    has answered it. So once this completion is delivered, every earlier request was
    processed, and any notification they should have sent would have been sent first.
    Returns the number of messages expected from now on."""
    turn_full(lab, "control: a completion that must be delivered", "hello", lab.app)
    check("only the control completion was sent, so nothing else was",
          sent_exactly(tg, expected + 1), len(tg.accepted()))
    return expected + 1


class Halt(Exception):
    """Stops the scenarios that depend on a failed one. The failure is already recorded."""


def redact(text):
    """Hides the dummy token, and anything shaped like a bot token, in logged text."""
    text = text.replace(TOKEN, "<token>")
    return re.sub(r"\d+:[A-Za-z0-9_-]{20,}", "<token>", text)


def diagnose(lab, tg=None):
    """Sanitized facts about a failed delivery: the sender and queue status, the methods
    Detachd requested from the mock and the statuses it got back, and the tail of the
    daemon log. No message text, no chat id and no token is printed."""
    print(f"      status:  {delivery_line(lab)}")
    if tg is not None:
        with tg.lock:
            methods = {m: tg.calls.count(m) for m in sorted(set(tg.calls))}
            statuses = [status for status, _ in tg.sends]
        print(f"      mock:    requests by method {methods}; send statuses {statuses}")
    if lab.log.exists() and tg is not None:  # the real-provider log may name your chat
        for line in lab.log.read_text(errors="replace").splitlines()[-20:]:
            print(f"      log:     {redact(line)[:300]}")


def require_sender(lab, tg, skipped):
    """A check that nothing is sent is meaningful only if the sender could send. Raises
    Halt, naming the skipped checks, unless the sender is connected."""
    print("\n-- sender readiness")
    ready = wait_until(lambda: delivery_line(lab).startswith("Delivery: connected;"))
    check("the sender connected to the bot and chat", ready, delivery_line(lab))
    if not ready:
        diagnose(lab, tg)
        raise Halt(f"the sender never connected; {skipped} skipped")


def notification_scenarios(lab, tg):
    app, private, other = lab.app, lab.app / "private", lab.root / "work/other"

    require_sender(lab, tg, "the notification scenarios were")
    print("\n-- completions reach Telegram")
    native, _, _ = turn_full(lab, "a completion in an enabled project", "hello", app)
    delivered = sent_exactly(tg, 1)
    check("one message was sent for it", delivered, len(tg.accepted()))
    if not delivered:
        diagnose(lab, tg)
        raise Halt("the first completion was not delivered; the notification scenarios were "
                   "skipped")
    first = tg.accepted()[0] if tg.accepted() else {}
    check("the message names the project and session, then gives the reply",
          header_session(first) is not None and plain(first).endswith(REPLY), plain(first))
    check("it went to the configured chat", first.get("chat_id") in (42, "42"), first)

    print("\n-- session identity across repeated completions")
    turn_full(lab, "the same session completes again", "again", app, resume=native)
    check("the second message was sent", sent_exactly(tg, 2), len(tg.accepted()))
    sessions = [header_session(m) for m in tg.accepted()]
    check("both messages name the same session",
          None not in sessions and len(set(sessions)) == 1, sessions)
    check("still one session record", len(lab.sessions()) == 1, lab.sessions())
    expected = 2

    print("\n-- preferences: a muted completion stays unsent, even after muting ends")
    check("global off is confirmed",
          "Notifications are off for every project." in lab.must("notify", "off"))
    turn_full(lab, "a completion while muted for every project", "hello", app)
    lab.must("notify", "on")
    expected = control(lab, tg, expected)

    check("project off is confirmed",
          "Notifications are off for project app." in lab.must("notify", "off", "app"))
    turn_full(lab, "a completion while muted by name", "hello", app)
    lab.must("notify", "on", "app")
    expected = control(lab, tg, expected)

    print("\n-- preferences: global off overrides a project that is on")
    lab.must("notify", "off")
    lab.must("notify", "on", "app")
    turn_full(lab, "a completion with its project on but global off", "hello", app)
    lab.must("notify", "on")
    expected = control(lab, tg, expected)

    print("\n-- disabled, unregistered and wandering sessions")
    before = len(lab.sessions())
    turn_full(lab, "a completion in a disabled nested project", "hello", private)
    turn_full(lab, "a completion outside every project", "hello", other)
    turn_full(lab, "a completion that cds into the disabled project", "mock:cd-private", app,
              allow_bash=True)
    expected = control(lab, tg, expected)
    check("none of them was recorded", len(lab.sessions()) == before + 1, lab.sessions())

    print("\n-- the daemon is down when a completion ends")
    lab.stop_daemon()
    _, _, hooks = turn_full(lab, "a completion while the daemon is down", "hello", app,
                            detachd_exit=1)
    lab.start_daemon()
    lost = [h for h in hooks if h.get("exit_code") == 1]
    stderr = (lost[0].get("stderr") or "") if len(lost) == 1 else ""
    check("the lost completion is reported once, with what to do",
          len(lost) == 1 and "was not sent" in stderr and "`detachd start`" in stderr, stderr)
    expected = control(lab, tg, expected)  # one more: the lost completion is not replayed

    print("\n-- queued notifications survive a crash")
    tg.default = 429  # Telegram throttles every send: known rejected, nothing is sent
    queued, _, _ = turn_full(lab, "a first completion, throttled", "hello", app)
    turn_full(lab, "a second completion in that session, throttled", "again", app,
              resume=queued)
    check("Telegram throttled a send and the completions wait",
          wait_until(lambda: tg.rejected() >= 1), tg.rejected())
    lab.kill_daemon()
    tg.default = 200
    lab.start_daemon()
    check("both waiting completions are sent once after the restart",
          sent_exactly(tg, expected + 2), len(tg.accepted()))
    expected += 2
    expected = control(lab, tg, expected)  # exact: no duplicate of either

    print("\n-- an oversized reply is stated, never truncated")
    before = len(tg.accepted())
    # Detachd's hook exits 1 with one diagnostic; the observation hook exits 0 quietly.
    # Hooks are identified by their exit codes, not by the order they ran in.
    _, _, hooks = turn_full(lab, "a reply above the notification size limit", "mock:big", app,
                            detachd_exit=1)
    diagnostic = [h for h in hooks if h.get("exit_code") == 1]
    quiet = [h for h in hooks if h.get("exit_code") == 0]
    stderr = (diagnostic[0].get("stderr") or "") if len(diagnostic) == 1 else ""
    reply_bytes = len(BIG_REPLY.encode("utf-8"))
    check("Detachd's hook prints one diagnostic: the reply's byte count and a queued notice",
          len(quiet) == 1 and not (quiet[0].get("stderr") or "")
          and stderr.startswith("detachd hook: ") and stderr.count("\n") == 1
          and f"the reply of {reply_bytes} bytes" in stderr and "a notice was queued" in stderr,
          [(h.get("exit_code"), h.get("stderr")) for h in hooks])
    check("one message was sent for it", sent_exactly(tg, before + 1), len(tg.accepted()))
    expected = before + 1
    notice = plain(tg.accepted()[-1]) if tg.accepted() else ""
    size = re.search(r"Reply text omitted: (\d+) bytes", notice)
    check("the notice states the size of the reply",
          size is not None and int(size.group(1)) == len(BIG_REPLY), notice[-300:])
    check("no part of the reply was sent",
          not any("line 0000" in plain(m) for m in tg.accepted()[before:]))

    print("\n-- sender health")
    check("status shows a connected sender and an empty queue",
          wait_until(lambda: "connected; 0 pending, 0 held, 0 failed" in delivery_line(lab)),
          delivery_line(lab))
    tg.default = 401  # the token is refused
    turn_full(lab, "a completion the bot refuses", "hello", app)
    check("status says the bot refused a send",
          wait_until(lambda: "the bot refused a send" in delivery_line(lab)), delivery_line(lab))
    check("the token appears in neither status nor the daemon log",
          TOKEN not in lab.detach("status").stdout and TOKEN not in lab.log.read_text())
    tg.default = 200


def credentials_missing(lab):
    print("\n-- the token file is missing")
    check("status says the token is unavailable",
          wait_until(lambda: "token unavailable" in delivery_line(lab)), delivery_line(lab))
    check("no token appears in status", TOKEN not in lab.detach("status").stdout)


def older_daemon_unconfigured(lab):
    print("\n-- new hook, older daemon, messaging not configured")
    turn_full(lab, "a completion the older daemon records without notifying", "hello", lab.app)
    check("the older daemon records the session (record-only fallback)",
          len(lab.sessions()) == 1, lab.sessions())


def older_daemon_configured(lab, tg):
    print("\n-- new hook, older daemon, messaging configured")
    _, _, hooks = turn_full(lab, "a completion the older daemon cannot notify", "hello", lab.app,
                            detachd_exit=1)
    diagnostic = [h for h in hooks if h.get("exit_code") == 1]
    stderr = (diagnostic[0].get("stderr") or "") if len(diagnostic) == 1 else ""
    check("the owner is told to restart the older daemon",
          "`detachd restart`" in stderr, stderr)
    check("the session is still recorded", len(lab.sessions()) == 1, lab.sessions())
    check("nothing is sent for a record-only turn", len(tg.accepted()) == 0, tg.accepted())


def older_hook(lab, tg):
    print("\n-- older hook, new daemon")
    require_sender(lab, tg, "the older-hook check was")
    turn_full(lab, "an older hook sends a turn without its reply", "hello", lab.app)
    check("the new daemon records the session",
          wait_until(lambda: len(lab.sessions()) == 1), lab.sessions())
    check("no notification is sent, since no reply text came with it",
          len(tg.accepted()) == 0, tg.accepted())


def tree_state(directory):
    """Names, inodes, sizes, modes and change times of a directory's entries. Contents are
    never read, so credentials stay unread. A changed file, or one replaced by a link,
    shows here."""
    state = []
    for entry in os.scandir(directory):
        info = entry.stat(follow_symlinks=False)
        state.append((entry.name, info.st_ino, info.st_size, info.st_mtime_ns,
                      info.st_ctime_ns, info.st_mode))
    return sorted(state)


def config_problems(config_dir):
    """Why a real configuration directory cannot be used, or [] if it can. Checks names
    and entry types with lstat only: a symlink is refused, and no file is opened."""
    problems = []
    if config_dir.name != "detachd" or not config_dir.is_dir():
        problems.append("the directory must be named detachd")
    for name in ["config.toml", "telegram.token"]:
        try:
            info = (config_dir / name).lstat()
        except FileNotFoundError:
            problems.append(f"{name} is missing")
            continue
        if stat.S_ISLNK(info.st_mode):
            problems.append(f"{name} is a symbolic link; use the real file")
        elif not stat.S_ISREG(info.st_mode):
            problems.append(f"{name} is not a regular file")
    return problems


def real_scenario(lab):
    print("\n-- one test message, then one completion")
    # The output is not shown: it may name the chat or carry provider text.
    check("notify test sent one test message and reported success",
          lab.detach("notify", "test").returncode == 0)
    require_sender(lab, None, "the completion was")
    lab.completion_native, _, _ = turn_full(lab, "a completion to the real chat", "hello",
                                            lab.app)
    check("the completion is recorded in exactly one session", len(lab.sessions()) == 1)
    drained = wait_until(lambda: "connected; 0 pending, 0 held, 0 failed" in delivery_line(lab),
                         timeout=120)
    check("the completion left the queue with nothing failed", drained, delivery_line(lab))


def completion_acknowledged(lab):
    """Run after the daemon has stopped. Checks, read-only, that the one completion was
    delivered and that its provider message is mapped to its session. The database is
    copied with its write-ahead log, and only the copy is opened. Nothing is sent."""
    print("\n-- the provider acknowledged the completion")
    check("the daemon stopped gracefully, so its database can be read", lab.stopped == "graceful",
          lab.stopped)
    if lab.stopped != "graceful" or lab.completion_native is None:
        return
    inspect = lab.root / "inspect"
    inspect.mkdir()
    source = lab.root / "data/detachd/detachd.db"
    for suffix in ["", "-wal", "-shm"]:
        if Path(f"{source}{suffix}").exists():
            shutil.copyfile(f"{source}{suffix}", inspect / f"detachd.db{suffix}")
    connection = sqlite3.connect(f"file:{inspect / 'detachd.db'}?mode=ro", uri=True)
    try:
        # The session is the one Claude reported for this turn, not one found by listing.
        found = connection.execute(
            "SELECT id FROM sessions WHERE agent = 'claude' AND native_session_id = ?",
            (lab.completion_native,),
        ).fetchall()
        check("the completion's session is the one Claude reported", len(found) == 1,
              len(found))
        if len(found) != 1:
            return
        session = found[0][0]
        rows = connection.execute("SELECT sequence, session_id, state FROM outbox").fetchall()
        mapped = connection.execute(
            "SELECT count(*) FROM delivered_parts d "
            "JOIN outbox o ON o.sequence = d.outbox_sequence "
            "JOIN message_mappings m ON m.provider_instance = d.provider_instance "
            "  AND m.conversation_id = d.conversation_id AND m.message_id = d.message_id "
            "WHERE o.session_id = ? AND m.session_id = ? AND o.state = 'delivered'",
            (session, session),
        ).fetchone()[0]
    finally:
        connection.close()
    # Session ids and states only: no content, chat id or message id is printed.
    check("the outbox holds exactly one row, for the completion", len(rows) == 1,
          [(s, st) for _, s, st in rows])
    own = [row for row in rows if row[1] == session]
    check("the completion's outbox row is delivered",
          len(own) == 1 and own[0][2] == "delivered", [(s, st) for _, s, st in rows])
    check("its one provider message is mapped to its session",
          mapped == 1, mapped)


def real_provider(options, detachd, claude, port):
    config_dir = Path(options.real_provider).expanduser().resolve()
    problems = config_problems(config_dir)
    if problems:
        sys.exit("--real-provider needs a detachd configuration directory:\n  - "
                 + "\n  - ".join(problems)
                 + "\nOnly names and entry types were checked. No file was read.")
    if not options.label:
        sys.exit("--label names the service under test, for example: --label official")
    if not sys.stdin.isatty():
        sys.exit("Real-provider mode asks for confirmation on a terminal. Nothing was sent.")
    print(f"""
This sends exactly two real messages through the configuration you supplied
(service: {options.label}): one test message, and one completion from a mock
session. Nothing else is sent. Your configuration and token files are not read
by this script, and none of their contents is printed.
""")
    if input("Type SEND to continue: ").strip() != "SEND":
        sys.exit("Not confirmed. Nothing was sent.")

    before = tree_state(config_dir)
    server = ThreadingHTTPServer(("127.0.0.1", 0), MockApi)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        phase(f"[real-provider] {options.label}", options, detachd, detachd, claude, port,
              real_scenario, prepare=lambda lab: lab.use_config_dir(config_dir),
              after_stop=completion_acknowledged, real_provider=True)
    finally:
        server.shutdown()
        # In finally: a run that ends with an exception still shows whether the
        # configuration was touched.
        check("the supplied configuration and token files are unchanged",
              tree_state(config_dir) == before)


def skip_first_run(lab):
    """Marks the scratch config as set up. First-run onboarding insists on
    reaching api.anthropic.com, whatever the base URL."""
    state = lab.root / "claude/.claude.json"
    config = json.loads(state.read_text()) if state.exists() else {}
    config["hasCompletedOnboarding"] = True
    config["customApiKeyResponses"] = {"approved": [lab.env["ANTHROPIC_API_KEY"]], "rejected": []}
    config.setdefault("projects", {})[str(lab.app)] = {"hasTrustDialogAccepted": True}
    state.write_text(json.dumps(config))


def interactive(lab):
    """You type; the script checks what was recorded."""
    skip_first_run(lab)
    print(f"""
Claude Code will open twice in {lab.app}.
Each time: type any prompt, wait for "{REPLY}", then type /exit.
If it asks anyway: trust the folder, and answer Yes to the custom (dummy) API key.
""")
    native = None
    for attempt in ["first", "resumed"]:
        input(f"Press Enter to start the {attempt} session... ")
        args = [lab.claude, "--resume", native] if native else [lab.claude]
        subprocess.run(args, cwd=lab.app, env=lab.env)
        rows = lab.sessions()
        print()
        check(f"one record after the {attempt} session", len(rows) == 1, rows)
        if len(rows) != 1:
            return
        if native is None:
            first = rows
            native = rows[0][2].removeprefix("claude:")
    check("the resumed session kept its record", rows == first, rows)
    seen = lab.observations()
    check("a Stop hook ran in both sessions, with one session id",
          len(seen) >= 2 and {o.get("session_id") for o in seen} == {native}, seen)


def user_settings():
    """A fingerprint of your own Claude settings, which must not change."""
    dirs = {Path.home() / ".claude"}
    if os.environ.get("CLAUDE_CONFIG_DIR"):
        dirs.add(Path(os.environ["CLAUDE_CONFIG_DIR"]))
    found = {}
    for file in (d / n for d in dirs for n in ["settings.json", "settings.local.json"]):
        if file.is_file():
            found[str(file)] = hashlib.sha256(file.read_bytes()).hexdigest()
    return found


def mock_real_path(lab, tg):
    """The real-provider scenario, run against the loopback mock. It exercises the same
    code, including the acknowledgment check, before any real message is ever sent."""
    real_scenario(lab)
    check("the mock received exactly the two messages", len(tg.accepted()) == 2,
          len(tg.accepted()))


def phase(title, options, daemon, hooks, claude, port, body, prepare=None, after_stop=None,
          real_provider=False):
    """Runs one scratch Detachd, with its own databases, through `body`, then cleans up.
    `after_stop` runs once the daemon has stopped, for read-only checks of its databases."""
    print(f"\n== {title}")
    lab = Lab(str(daemon), claude, port, hooks_detachd=str(hooks), real_provider=real_provider)
    finished = False
    try:
        version = lab.run([lab.claude, "--version"]).stdout.strip()
        print(f"claude:  {version}\ndetachd: {daemon}\nhooks:   {hooks}\nscratch: {lab.root}\n")
        if prepare:
            prepare(lab)
        lab.setup(version)
        try:
            body(lab)
        except Halt as halt:
            print(f"\nstopped: {halt}")
            failures.append(str(halt))
        try:
            lab.teardown_hooks()
        except Exception as error:
            print(f"\nhooks: {error}")
            failures.append("hooks: your Claude settings were not restored")
        finished = True
    finally:
        # Cleanup runs even after a failure, and its own errors are recorded without
        # replacing the original exception or the failures already counted.
        try:
            lab.stopped = lab.stop_daemon()
            if lab.stopped not in ("graceful", "not running"):
                print(f"\ncleanup: the scratch daemon stopped as: {lab.stopped}")
                failures.append(f"cleanup: the scratch daemon stopped as: {lab.stopped}")
        except Exception as error:
            lab.stopped = "failed"
            print(f"\ncleanup: {error}")
            failures.append("cleanup: the scratch daemon did not stop")
        if after_stop:
            try:
                after_stop(lab)
            except Exception as error:
                print(f"\ninspection: {error}")
                failures.append("inspection: the daemon's database could not be read")
        if options.keep or failures or not finished:
            print(f"\nScratch directory kept: {lab.root}\n"
                  "It may hold sensitive metadata (the daemon log, the databases and, in a "
                  "real-provider run, your chat id and message text). Keep it private and "
                  f"delete it when finished: rm -rf {lab.root}")
        else:
            shutil.rmtree(lab.root)
            print(f"\nScratch directory removed: {lab.root}")


def mock_phases(options, detachd, claude, port):
    """Everything automated, with the mock model and mock provider."""
    phase("[mock-model] milestone 3: sessions, messaging not configured", options,
          detachd, detachd, claude, port, milestone_three)

    tg = TelegramMock()
    threading.Thread(target=tg.serve_forever, daemon=True).start()
    try:
        phase("[mock-provider] notifications through the daemon", options, detachd, detachd,
              claude, port, lambda lab: notification_scenarios(lab, tg),
              prepare=lambda lab: lab.configure_telegram(tg))
    finally:
        tg.shutdown()
        tg.server_close()

    tg = TelegramMock()
    threading.Thread(target=tg.serve_forever, daemon=True).start()
    try:
        phase("[mock-provider] the real-provider path, against the mock", options, detachd,
              detachd, claude, port, lambda lab: mock_real_path(lab, tg),
              prepare=lambda lab: lab.configure_telegram(tg),
              after_stop=completion_acknowledged)
    finally:
        tg.shutdown()
        tg.server_close()

    tg = TelegramMock()
    threading.Thread(target=tg.serve_forever, daemon=True).start()
    try:
        phase("[mock-provider] the token file is missing", options, detachd, detachd, claude,
              port, credentials_missing,
              prepare=lambda lab: lab.configure_telegram(tg, write_token=False))
    finally:
        tg.shutdown()
        tg.server_close()

    if options.old_detachd:
        old = Path(options.old_detachd).resolve()
        if not os.access(old, os.X_OK):
            sys.exit(f"Not an executable: {old}")
        print("\nOlder daemon: the baseline build. Its databases are never shared with the new one.")
        phase("[mock-model] new hook, older daemon, messaging not configured", options,
              old, detachd, claude, port, older_daemon_unconfigured)

        tg = TelegramMock()
        threading.Thread(target=tg.serve_forever, daemon=True).start()
        try:
            phase("[mock-provider] new hook, older daemon, messaging configured", options,
                  old, detachd, claude, port, lambda lab: older_daemon_configured(lab, tg),
                  prepare=lambda lab: lab.configure_telegram(tg))
        finally:
            tg.shutdown()
            tg.server_close()

        tg = TelegramMock()
        threading.Thread(target=tg.serve_forever, daemon=True).start()
        try:
            phase("[mock-provider] older hook, new daemon", options, detachd, old, claude, port,
                  lambda lab: older_hook(lab, tg),
                  prepare=lambda lab: lab.configure_telegram(tg))
        finally:
            tg.shutdown()
            tg.server_close()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--detachd", required=True, help="the detachd executable to test")
    parser.add_argument("--claude", default=shutil.which("claude"), help="default: from PATH")
    parser.add_argument("--old-detachd", help="the pre-checkpoint-6 baseline build, for "
                        "older-daemon compatibility")
    parser.add_argument("--interactive", action="store_true", help="you drive the Claude UI")
    parser.add_argument("--real-provider", metavar="CONFIG_DIR",
                        help="a detachd configuration directory for a real service (opt-in)")
    parser.add_argument("--label", help="with --real-provider: the service, e.g. official")
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory")
    options = parser.parse_args()
    if os.geteuid() == 0:
        sys.exit("Run this as a normal user: the Detachd daemon refuses to run as root.")
    if not options.claude:
        sys.exit("No `claude` on PATH; pass --claude /path/to/claude.")
    # Everything created from here on, by this script or by the programs it starts, is
    # owner-only, so scratch directories never hold readable copies of your settings.
    os.umask(0o077)
    detachd = Path(options.detachd).resolve()
    if not os.access(detachd, os.X_OK):
        sys.exit(f"Not an executable: {detachd}")

    before = user_settings()
    server = ThreadingHTTPServer(("127.0.0.1", 0), MockApi)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    claude = str(Path(options.claude).absolute())
    try:
        managed = Path("/etc/claude-code/managed-settings.json")
        if managed.exists():
            print(f"note: {managed} applies to these runs too and may block hooks\n")
        if options.real_provider:
            real_provider(options, detachd, claude, server.server_port)
        elif options.interactive:
            phase("[mock-model] interactive", options, detachd, detachd, claude,
                  server.server_port, interactive)
        else:
            mock_phases(options, detachd, claude, server.server_port)
    finally:
        server.shutdown()
        check("your own Claude settings are unchanged", user_settings() == before)

    check("the mock model served Claude's requests", MockApi.requests > 0)
    print("\nALL CHECKS PASSED" if not failures else f"\n{len(failures)} CHECK(S) FAILED")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()

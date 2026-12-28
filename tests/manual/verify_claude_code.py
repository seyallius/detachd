#!/usr/bin/env python3
"""Check the Claude Code integration with the real `claude` and a mock model API.

    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd
    python3 -I tests/manual/verify_claude_code.py --detachd target/release/detachd --interactive

Everything (home, Claude config, Detachd runtime, config and data, projects) is
created under a fresh /tmp directory and deleted afterwards. The API key is a
dummy and the only reachable API is a mock on 127.0.0.1. Your own Claude
settings are compared before and after. Exit status 0 means every check passed.
"""

import argparse
import hashlib
import json
import os
import shlex
import shutil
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
        return {"type": "text", "text": ""}, {"type": "text_delta", "text": REPLY}, "end_turn"


failures = []


def check(label, passed, detail=""):
    print(f"{'ok  ' if passed else 'FAIL'}  {label}")
    if not passed:
        failures.append(label)
        if detail != "":
            print(f"      got: {str(detail)[-800:]}")


class Lab:
    """The scratch directories, environment and daemon."""

    def __init__(self, detachd, claude, port):
        # Under /tmp whatever TMPDIR says: a Unix socket path must stay short.
        self.root = Path(tempfile.mkdtemp(prefix="detachd-verify-", dir="/tmp")).resolve()
        for name in ["home", "claude", "data", "config", "bin", "work/app/sub",
                     "work/app/private", "work/other"]:
            (self.root / name).mkdir(parents=True, exist_ok=True)
        (self.root / "run").mkdir(mode=0o700)
        (self.root / "bin/claude").symlink_to(claude)
        self.detachd = detachd
        self.claude = str(self.root / "bin/claude")
        self.app = self.root / "work/app"
        self.settings = self.root / "claude/settings.json"
        self.observed = self.root / "observed.jsonl"
        self.log = self.root / "daemon.log"
        self.daemon = None
        url = f"http://127.0.0.1:{port}"
        dead = "http://127.0.0.1:9"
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
            # Anything that is not the mock goes to a closed port.
            "HTTP_PROXY": dead, "HTTPS_PROXY": dead, "http_proxy": dead, "https_proxy": dead,
            "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
        }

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

    def stop_daemon(self):
        if self.daemon and self.daemon.poll() is None:
            self.daemon.terminate()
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

        installed = self.must("hooks", "install")
        check("hooks install reports success", "Installed the Claude Code hook" in installed,
              installed)
        check("detachd finds and recognises this claude",
              f"Claude:   {version.split()[0]} " in installed, installed)
        check("hooks install is repeatable",
              "already installed" in self.must("hooks", "install"))
        text = self.settings.read_text()
        check("the existing hook is preserved and Detachd's added once",
              "observer.py" in text and text.count("# detachd-managed") == 1, text)
        status = self.detach("status").stdout
        check("status shows the hook installed", "Hooks:    installed" in status, status)

    def teardown_hooks(self):
        self.must("hooks", "remove")
        check("hooks remove restores the original settings",
              json.loads(self.settings.read_text()) == self.original, self.settings.read_text())


def headless(lab, prompt, cwd, resume=None, allow_bash=False):
    """Runs `claude -p`, returning the process, its events and its result event."""
    args = [lab.claude, "-p", prompt, "--output-format", "stream-json", "--verbose",
            "--include-hook-events"]
    if resume:
        args += ["--resume", resume]
    if allow_bash:
        args += ["--allowedTools", "Bash"]
    done = lab.run(args, cwd=cwd)
    events = [json.loads(line) for line in done.stdout.splitlines() if line.startswith("{")]
    result = next((e for e in events if e.get("type") == "result"), {})
    return done, events, result


def turn(lab, label, prompt, cwd, resume=None, allow_bash=False):
    """One headless turn that must work. Returns the native session id and what
    your hook saw: (CLAUDE_PROJECT_DIR, cwd)."""
    before = len(lab.observations())
    done, events, result = headless(lab, prompt, cwd, resume, allow_bash)
    hooks = [e for e in events
             if e.get("subtype") == "hook_response" and e.get("hook_event") == "Stop"]

    print(f"\n-- {label}")
    check("claude completed the turn", done.returncode == 0 and result.get("is_error") is False,
          done.stderr or done.stdout)
    check("both Stop hooks ran (yours and Detachd's): exit 0, no output",
          len(hooks) == 2 and all(h.get("exit_code") == 0 and not h.get("stdout") for h in hooks),
          [(h.get("exit_code"), h.get("stdout"), h.get("stderr")) for h in hooks])
    new = lab.observations()[before:]
    seen = (new[0].get("project_dir"), new[0].get("cwd")) if len(new) == 1 else None
    return result.get("session_id"), seen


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
    done, _, result = headless(lab, "from sub", sub, resume=native)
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


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--detachd", required=True, help="the detachd executable to test")
    parser.add_argument("--claude", default=shutil.which("claude"), help="default: from PATH")
    parser.add_argument("--interactive", action="store_true", help="you drive the Claude UI")
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory")
    options = parser.parse_args()
    if os.geteuid() == 0:
        sys.exit("Run this as a normal user: the Detachd daemon refuses to run as root.")
    if not options.claude:
        sys.exit("No `claude` on PATH; pass --claude /path/to/claude.")
    detachd = Path(options.detachd).resolve()
    if not os.access(detachd, os.X_OK):
        sys.exit(f"Not an executable: {detachd}")

    before = user_settings()
    server = ThreadingHTTPServer(("127.0.0.1", 0), MockApi)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    lab = Lab(str(detachd), str(Path(options.claude).absolute()), server.server_port)
    finished = False
    try:
        version = lab.run([lab.claude, "--version"]).stdout.strip()
        print(f"claude:  {version}\ndetachd: {detachd}\nscratch: {lab.root}\n")
        managed = Path("/etc/claude-code/managed-settings.json")
        if managed.exists():
            print(f"note: {managed} applies to these runs too and may block hooks\n")
        lab.setup(version)
        (interactive if options.interactive else automated)(lab)
        lab.teardown_hooks()
        check("the mock served Claude's requests", MockApi.requests > 0)
        finished = True
    finally:
        lab.stop_daemon()
        server.shutdown()
        check("your own Claude settings are unchanged", user_settings() == before)
        if options.keep or failures or not finished:
            print(f"\nScratch directory kept: {lab.root}\nDelete it with: rm -rf {lab.root}")
        else:
            shutil.rmtree(lab.root)
            print(f"\nScratch directory removed: {lab.root}")

    print("\nALL CHECKS PASSED" if not failures else f"\n{len(failures)} CHECK(S) FAILED")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()

"""Native TUI smoke check: python3 kaji-terminal-smoke.py /path/to/kaji --engine legacy

Requires tmux, git and Python 3. Uses isolated temporary state and a localhost
fixture provider. Repeat with --engine state-machine. This is not a benchmark.
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import threading
import time


parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("--engine", choices=["legacy", "state-machine"], required=True)
args = parser.parse_args()
root = Path(tempfile.mkdtemp(prefix="kaji-terminal-smoke-"))
project = root / "project"
project.mkdir()
(project / "note.txt").write_text("DOCUMENT_FIXTURE_42\n", encoding="utf-8")
(root / "config").mkdir()
(root / "config/config.yaml").write_text(
    "KAJI_PROVIDER: openai\nKAJI_MODEL: terminal-fixture\nKAJI_MODE: approve\n"
    "extensions:\n  developer:\n    enabled: true\n    type: platform\n"
    "    name: developer\n    description: Developer\n    bundled: true\n"
    "    available_tools: []\n"
)
subprocess.run(["git", "init", "-q", str(project)], check=True)
requests = []


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(body)
        messages = body["messages"]
        last_user = next((m for m in reversed(messages) if m["role"] == "user"), {})
        prompt = str(last_user.get("content", ""))
        if "approve-fixture" in prompt:
            marker, filename = "APPROVE_DONE", "approved.txt"
        elif "deny-fixture" in prompt:
            marker, filename = "DENY_DONE", "denied.txt"
        else:
            marker, filename = "CHAT_DONE_42", None
        tools = [t["function"]["name"] for t in body.get("tools", [])]
        name = next((t for t in tools if t == "shell" or t.endswith("__shell")), None)
        if filename and name and messages[-1]["role"] != "tool":
            delta = {"role": "assistant", "tool_calls": [{"index": 0,
                "id": "terminal-" + filename, "type": "function",
                "function": {"name": name, "arguments": json.dumps({
                    "command": "printf fixture > " + filename, "timeout_secs": 5})}}]}
            finish = "tool_calls"
        else:
            delta = {"role": "assistant", "content": marker if name else "FIXTURE_AUXILIARY"}
            finish = "stop"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for value in [
            {"id": "fixture", "object": "chat.completion.chunk", "created": 1,
             "model": "terminal-fixture", "choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
            {"id": "fixture", "object": "chat.completion.chunk", "created": 1,
             "model": "terminal-fixture", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
        ]:
            self.wfile.write(("data: " + json.dumps(value) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
socket = "kaji-smoke-" + str(os.getpid())
tmux_conf = root / "tmux.conf"
tmux_conf.write_text("set -g remain-on-exit on\nset -g status off\n")
env = {
    "KAJI_PATH_ROOT": str(root), "KAJI_MEMORY_DIR": str(root / "memory"),
    "KAJI_DISABLE_KEYRING": "1", "KAJI_SHELL_SANDBOX": "off",
    "KAJI_PROVIDER": "openai", "KAJI_MODEL": "terminal-fixture", "KAJI_MODE": "approve",
    "KAJI_STATE_MACHINE": "1" if args.engine == "state-machine" else "0",
    "OPENAI_BASE_URL": "http://127.0.0.1:" + str(server.server_port) + "/v1",
    "OPENAI_API_KEY": "fake-local-fixture-key", "KAJI_MOUSE": "0",
    "GIT_AUTHOR_NAME": "Kaji fixture", "GIT_AUTHOR_EMAIL": "fixture@invalid.test",
    "GIT_COMMITTER_NAME": "Kaji fixture", "GIT_COMMITTER_EMAIL": "fixture@invalid.test",
}


def tmux(*command, check=True):
    return subprocess.run(["tmux", "-L", socket, "-f", str(tmux_conf), *command],
                          text=True, capture_output=True, check=check).stdout


def capture():
    return tmux("capture-pane", "-p", "-t", "smoke:0.0")


def wait_for(needle, label, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        screen = capture()
        if needle in screen:
            (root / (label + ".txt")).write_text(screen)
            return screen
        if tmux("display-message", "-p", "-t", "smoke:0.0", "#{pane_dead}").strip() == "1":
            raise AssertionError("CLI exited: " + screen)
        time.sleep(0.05)
    (root / (label + "-timeout.txt")).write_text(capture())
    raise AssertionError("Timed out waiting for " + repr(needle) + "; " + str(root))


def send_text(value):
    tmux("send-keys", "-t", "smoke:0.0", "-l", value)
    tmux("send-keys", "-t", "smoke:0.0", "Enter")


def wait_idle(label):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        screen = capture()
        if any(line.lstrip().startswith("message ") for line in screen.splitlines()):
            (root / (label + "-idle.txt")).write_text(screen)
            return
        time.sleep(0.05)
    raise AssertionError("Turn did not finish: " + str(root))


def launch(resume=False):
    command = ["env", "-u", "KAJI_PROFILE", *[k + "=" + v for k, v in env.items()], str(args.binary.resolve())]
    if resume:
        command += ["tui", "--resume"]
    tmux("new-session", "-d", "-s", "smoke", "-x", "80", "-y", "24",
         "-c", str(project), shlex.join(command))


print("Artifacts:", root, flush=True)
checks = []
try:
    launch()
    wait_for("welcome to kaji", "startup-80x24")
    checks.append("bare kaji opens TUI in repository")
    tmux("resize-window", "-t", "smoke:0", "-x", "40", "-y", "24")
    wait_for("welcome to kaji", "startup-40x24")
    tmux("resize-window", "-t", "smoke:0", "-x", "80", "-y", "24")
    send_text("/open note.txt")
    wait_for("DOCUMENT_FIXTURE_42", "document")
    assert not requests, "Local document preview unexpectedly called provider"
    tmux("send-keys", "-t", "smoke:0.0", "Escape")
    time.sleep(0.15)
    checks.append("local document reader, zero model calls")
    send_text("Inspect @note.txt")
    time.sleep(0.15)
    tmux("send-keys", "-t", "smoke:0.0", "Enter")
    wait_for("CHAT_DONE_42", "attachment")
    wait_idle("attachment")
    assert "DOCUMENT_FIXTURE_42" in json.dumps(requests), "Attachment absent from request"
    checks.append("attachment sent to local fixture provider")
    send_text("approve-fixture")
    wait_for("approved.txt", "approval")
    assert not (project / "approved.txt").exists(), "Command executed before approval"
    tmux("send-keys", "-t", "smoke:0.0", "y")
    wait_for("APPROVE_DONE", "approved")
    wait_idle("approved")
    assert (project / "approved.txt").read_text() == "fixture"
    checks.append("approval required; y executes command")
    send_text("deny-fixture")
    wait_for("denied.txt", "denial")
    tmux("send-keys", "-t", "smoke:0.0", "n")
    wait_for("DENY_DONE", "denied")
    wait_idle("denied")
    assert not (project / "denied.txt").exists(), "Denied command executed"
    checks.append("n refuses command")
    tmux("send-keys", "-t", "smoke:0.0", "C-c")
    deadline = time.monotonic() + 15
    while tmux("display-message", "-p", "-t", "smoke:0.0", "#{pane_dead}").strip() != "1":
        assert time.monotonic() < deadline, "CLI failed to quit"
        time.sleep(0.05)
    assert tmux("display-message", "-p", "-t", "smoke:0.0", "#{pane_dead_status}").strip() == "0"
    tmux("kill-session", "-t", "smoke")
    launch(resume=True)
    screen = wait_for("DENY_DONE", "resume")
    assert "welcome to kaji" not in screen, "Repeated welcome on resume"
    assert not (project / "denied.txt").exists()
    checks.append("clean exit and session resume")
    print(json.dumps({"engine": args.engine, "checks": checks, "requests": len(requests), "artifacts": str(root)}), flush=True)
finally:
    (root / "requests.json").write_text(json.dumps(requests, indent=2))
    (root / "checks.json").write_text(json.dumps(checks, indent=2))
    tmux("kill-server", check=False)
    server.shutdown()

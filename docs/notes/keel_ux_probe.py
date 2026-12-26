"""Offline CLI behavior probes. Run with Python 3 on Unix, passing a built keel binary."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        actions = self.server.actions
        cmd = actions.pop(0) if actions else None
        self.server.count += 1
        if cmd:
            tool, args = "bash", {"command": cmd}
            if self.server.mode != "direct":
                tool, args = "script", dict(label="Checking sample behavior",
                                            code=f"return tools.bash({json.dumps(args)})")
            call = dict(index=0, id=f"c{self.server.count}", type="function",
                        function=dict(name=tool, arguments=json.dumps(args)))
            frames = [({"tool_calls": [call]}, None), ({}, "tool_calls")]
        else:
            frames = [({"content": f"Answer {self.server.count}"}, "stop")]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta, reason in frames:
            body = dict(choices=[dict(index=0, delta=delta, finish_reason=reason)])
            self.wfile.write(f"data: {json.dumps(body)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


def probe(binary, mode, name, actions, flags, stdin="", interactive=False, dirty=False):
    with tempfile.TemporaryDirectory() as tmp, http.server.HTTPServer(("127.0.0.1", 0), Provider) as server:
        work = Path(tmp) / "repo"
        work.mkdir()
        env = dict(HOME=tmp, USERPROFILE=tmp, KEEL_DATA_DIR=tmp, PATH=os.environ["PATH"],
                   KEEL_NEURALWATT_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                   NEURALWATT_API_KEY="local-placeholder", GIT_CONFIG_NOSYSTEM="1")
        subprocess.run(["git", "init", "-q"], cwd=work, env=env, check=True)
        if dirty:
            (work / "existing").write_text("unrelated")
        scripts = [] if dirty else [("test.sh", 0), ("check.sh", 1)]
        for script, code in scripts:
            path = work / script
            path.write_text(f"#!/bin/sh\necho ran-{code}\nexit {code}\n")
            path.chmod(0o700)
        server.actions, server.count, server.mode = actions, 0, mode
        threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True).start()
        args = [binary, "chat", "neuralwatt/deepseek-v4.1-flash", "--no-instructions", "--tool-mode", mode]
        if not interactive:
            args += ["--prompt", "probe"]
        try:
            run = subprocess.run(args + flags.split(), cwd=work, env=env, input=stdin,
                                 capture_output=True, text=True, timeout=12)
            print(f"\n{name} | exit {run.returncode} | requests {server.count} | result file {(work/'result').exists()}")
            print(run.stdout.strip(), run.stderr.strip(), sep="\n")
            result = (work / "result").exists()
            stdout, stderr = run.stdout, run.stderr
            checks = {
                "shell edit": result and "[end]" in stdout and "workspace_changes=1" in stdout,
                "preexisting changes": "no changes in the workspace" in stderr,
                "repeat green": "test_improvements=1 " in stdout and "[stalled_repeated_call]" in stdout,
                "masked failure": "last unknown" in stderr and "Answer 2" not in stdout,
                "edit after green": result and "last stale" in stderr,
                "two tasks": server.count == 4 and stdout.count("Answer") == 2 and stderr.count("[verify]") == 2,
                "approval preview": "2 | echo done > result" in stderr and not result,
                "pasted task": server.count == 1 and stdout.count("Answer") == 1,
                "fresh pass": server.count == 2 and "last passed" in stderr and "[verify]" not in stderr,
            }
            expected = {"preexisting changes": 3, "repeat green": 1}.get(name, 0)
            if run.returncode != expected or not checks[name]:
                raise AssertionError(f"{mode}: {name} did not satisfy its contract")
        finally:
            server.shutdown()


def check_terminal(binary, approve):
    """Check the real terminal decision and graceful Ctrl-C on a live process."""
    import pty
    import select
    import signal
    import time

    with tempfile.TemporaryDirectory() as tmp, http.server.HTTPServer(("127.0.0.1", 0), Provider) as server:
        work = Path(tmp) / "repo"
        work.mkdir()
        server.actions = ["echo hi\necho started > marker\nsleep 30"]
        server.count, server.mode = 0, "direct"
        threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True).start()
        env = dict(HOME=tmp, USERPROFILE=tmp, KEEL_DATA_DIR=tmp, PATH=os.environ["PATH"],
                   KEEL_NEURALWATT_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                   NEURALWATT_API_KEY="placeholder", TERM="xterm")
        master, slave = pty.openpty()
        args = [binary, "chat", "neuralwatt/deepseek-v4.1-flash", "--no-instructions",
                "--tool-mode", "direct", "--prompt", "probe"]
        proc = subprocess.Popen(args, cwd=work, env=env, stdin=slave, stdout=slave, stderr=slave)
        try:
            data = b""
            deadline = time.monotonic() + 10
            while b"allow?" not in data and time.monotonic() < deadline:
                if select.select([master], [], [], 0.2)[0]:
                    data += os.read(master, 4096)
            assert b"allow?" in data and b"3 | sleep 30" in data, data
            marker = work / "marker"
            assert not marker.exists()
            os.write(master, b"y\n" if approve else b"n\n")
            if approve:
                while not marker.exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                assert marker.exists()
                proc.send_signal(signal.SIGINT)
                assert proc.wait(5) == 130, proc.returncode
                assert any('"type":"effect"' in path.read_text() for path in Path(tmp).rglob("*.jsonl"))
            else:
                assert proc.wait(5) == 0 and not marker.exists()
            print(f"Terminal approval {approve} | exit {proc.returncode}")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)
            os.close(slave)
            server.shutdown()


if __name__ == "__main__":
    exe = str(Path(sys.argv[1]).resolve(strict=True))
    for mode in ("direct", "code", "hybrid"):
        print(f"\n=== {mode} ===")
        probe(exe, mode, "shell edit", ["echo done > result"], "--yes --budget-discipline")
        probe(exe, mode, "preexisting changes", [], "--yes --require-changes", dirty=True)
        probe(exe, mode, "repeat green", ["./test.sh"] * 5, "--yes --budget-discipline")
        probe(exe, mode, "masked failure", ["./check.sh || true"], "--yes --test-loop")
        probe(exe, mode, "edit after green", ["./test.sh", "echo later > result"], "--yes --test-loop")
        probe(exe, mode, "two tasks", [], "--yes --test-loop", "first\nsecond\n/exit\n", True)
        probe(exe, mode, "pasted task", [], "--yes", "\x1b[200~first\nsecond\x1b[201~\n/exit\n", True)
        probe(exe, mode, "fresh pass", ["./test.sh"], "--yes --test-loop")
        probe(exe, mode, "approval preview", ["echo hello\necho done > result"], "", "n\n")
    check_terminal(exe, False)
    check_terminal(exe, True)

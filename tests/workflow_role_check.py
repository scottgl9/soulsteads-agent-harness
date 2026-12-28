"""Run the role-check example with a CLI and a model that always says READY."""

from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread

from fixtures.scripted_provider import MODEL, ScriptedRequestHandler, response


class Ready(ScriptedRequestHandler):
    def do_POST(self):
        request = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests.append(json.loads(request))
        body = json.dumps(response({"content": "READY"})).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


example = Path(__file__).resolve().parents[1] / "examples/workflows/role-check/run.py"
binary = Path(sys.argv[1]).resolve(strict=True)
with HTTPServer(("127.0.0.1", 0), Ready) as server, tempfile.TemporaryDirectory() as tmp:
    config = Path(tmp).resolve() / "worker.toml"
    config.write_text(
        f'[agent]\nid="worker"\n[provider]\nmodel="{MODEL}"\n'
        f'base_url="http://127.0.0.1:{server.server_port}/v1"\n[grants]\ntools=[]\n'
    )
    server.requests = []
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        for flags, code, status in [([], 0, "completed"), (["--invalid"], 1, "failed")]:
            run = subprocess.run(
                [sys.executable, "-B", example, "--harness", binary, "--config", config, *flags],
                cwd=tmp, capture_output=True, text=True, timeout=30,
                env={**os.environ, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"},
            )
            assert run.returncode == code, run
            assert run.stderr.strip() == f"teammates inspect exited {code}", run
            report = json.loads(run.stdout)
            assert report["status"] == status, report
            assert report["reason"] == ("artifact_unavailable" if flags else None)
            first, last = report["steps"]
            log = {"name": "inspection_log", "status": "passed"}
            accepted = {"name": "role_accepted", "status": "failed" if flags else "passed"}
            assert first["gates"] == [log] and last["gates"] == [log, accepted], report
            print(f"Inspection exit {code}, both log checks passed, workflow {status}")
        assert len(server.requests) == 4
        assert server.requests[:2] == server.requests[2:]
    finally:
        server.shutdown()
        thread.join()

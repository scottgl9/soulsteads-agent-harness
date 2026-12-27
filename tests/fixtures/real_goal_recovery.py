"""Disposable Workboard + real local model + installed Harness process recovery."""
import argparse
import hashlib
import http.server
import json
import os
import pathlib
import re
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--harness", required=True, type=pathlib.Path)
parser.add_argument("--workboard", required=True, type=pathlib.Path)
parser.add_argument("--llama-server", type=pathlib.Path)
parser.add_argument("--gguf", type=pathlib.Path)
parser.add_argument("--provider-base-url", help="An existing private OpenAI-compatible model endpoint")
parser.add_argument("--model", help="Model offered by --provider-base-url")
parser.add_argument("--verify-mcp", action="store_true", help="Check Workboard schema admission before the real goal attempt")
parser.add_argument("--source-commit", help="Full commit used to build the supplied Harness binary")
args = parser.parse_args()
if args.source_commit and (
    len(args.source_commit) != 40 or any(c not in "0123456789abcdef" for c in args.source_commit)
):
    parser.error("--source-commit must be a full lowercase Git commit SHA")
harness, wb = (str(p.resolve(strict=True)) for p in (args.harness, args.workboard))
if args.provider_base_url:
    address = urllib.parse.urlsplit(args.provider_base_url)
    if (args.llama_server or args.gguf or not args.model or any(ch.isspace() for ch in args.model)
            or address.scheme not in {"http", "https"} or not address.hostname
            or address.username or address.password or address.query or address.fragment
            or not address.path.rstrip("/").endswith("/v1")):
        parser.error("Use an approved credential-free /v1 provider URL and --model, or a llama-server and GGUF.")
    server_bin = gguf = None
    provider_base = args.provider_base_url.rstrip("/")
    model_name = args.model
else:
    if not args.llama_server or not args.gguf or args.model:
        parser.error("Supply --llama-server with --gguf, or --provider-base-url with --model.")
    server_bin, gguf = (str(p.resolve(strict=True)) for p in (args.llama_server, args.gguf))
    provider_base = None
    model_name = "qwen-fixture"
fixture_env = {k: os.environ[k] for k in ("PATH", "LANG", "LC_ALL") if k in os.environ}
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
expected = "local model wrote once"
expected_digest = hashlib.sha256(expected.encode()).hexdigest()
idle_seconds = 1.0
viewer = "wbv_" + "0" * 64
requests = []
hold_seen = threading.Event()
release_hold = threading.Event()
response_observed = []
probe_requests = []
probe_prompt = "Confirm the disposable setup without invoking a tool."

def sha256(path):
    with open(path, "rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
        return digest.hexdigest()


def reviewer_accepts(path):
    return sha256(path) == expected_digest


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def await_url(url, headers=None, seconds=60):
    for _ in range(seconds * 20):
        try:
            req = urllib.request.Request(url, headers=headers or {})
            with opener.open(req, timeout=1) as reply:
                return json.load(reply)
        except (OSError, urllib.error.URLError):
            time.sleep(.05)
    raise RuntimeError("service readiness timed out")

with tempfile.TemporaryDirectory(prefix="hroad-real-recovery-") as temp:
    d = pathlib.Path(temp)
    home = d / "home"
    workdir = d / "ws"
    workdir.mkdir()
    db = d/"fixture.sqlite3"

    def work(op, actor="worker", expected_error=None, **args):
        p = subprocess.run([wb, "--db", str(db), "--actor", actor, "run", json.dumps(dict(op=op, **args))],
                           capture_output=True, check=False, env=fixture_env, timeout=15)
        if expected_error is not None:
            result = json.loads(p.stdout)
            assert p.returncode != 0 and result["error"]["code"] == expected_error, result
            return result["error"]
        p.check_returncode()
        return json.loads(p.stdout)["result"]

    def issue():
        return work("issue_get", key="QA-1")["issue"]

    def advance(state):
        return work("issue_transition", key="QA-1", state=state, expected_revision=issue()["revision"])

    work("agent_register", id="worker", name="Worker")
    work("agent_register", id="reviewer", name="Reviewer")
    work("project_create", key="QA", name="Local qualification")
    epic = work("issue_create", project="QA", kind="epic", title="Disposable QA epic", assignee="worker")
    advance("ready"); advance("in_progress")
    pre_submission_revision = issue()["revision"]
    proposal = work("issue_submit", key="QA-1", expected_revision=pre_submission_revision,
                    summary="Independent reviewer verifies disposable fixture",
                    evidence=[{"reference":"test://local", "summary":"Expected local test artifact"}])
    assert issue()["state"] == "in_review"
    board_port = free_port()
    board = subprocess.Popen([wb, "--db", str(db), "web", "--listen", f"127.0.0.1:{board_port}"],
                             env={**fixture_env, "WORKBOARD_DASHBOARD_VIEWER_KEY_SHA256": hashlib.sha256(viewer.encode()).hexdigest()},
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    model_log = model = None
    if server_bin:
        model_port = free_port()
        provider_base = f"http://127.0.0.1:{model_port}/v1"
        model_log = open(d/"model.log", "w")
        model = subprocess.Popen([server_bin, "--model", gguf, "--alias", model_name, "--host", "127.0.0.1",
                                  "--port", str(model_port), "--ctx-size", "4096", "--threads", "2", "--parallel", "1", "--jinja"],
                                  stdout=model_log, stderr=subprocess.STDOUT, env=fixture_env)

    class LocalProxy(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_): pass
        def do_POST(self):
            assert self.path == "/v1/chat/completions"
            data = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(data)
            if body["messages"][-1].get("content") == probe_prompt:
                probe_requests.append(body)
                out = json.dumps({
                    "model": model_name,
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "Setup checked."},
                                 "finish_reason": "stop"}],
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)
                return
            requests.append(body)
            if len(requests) == 2:
                hold_seen.set()
                release_hold.wait(timeout=45)
                return
            body["max_tokens"] = 250 if server_bin else 800
            body["temperature"] = 0
            req = urllib.request.Request(f"{provider_base}/chat/completions",
                                         data=json.dumps(body).encode(), headers={"Content-Type":"application/json"})
            try:
                with opener.open(req, timeout=45) as reply:
                    out = reply.read()
                response_observed.append(json.loads(out))
                self.send_response(200)
            except urllib.error.HTTPError as exc:
                self.send_response(exc.code)
                out = exc.read()
                response_observed.append(json.loads(out))
            self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(out)))
            self.end_headers(); self.wfile.write(out)

    proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LocalProxy)
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    cli = None

    def verify_mcp_schema():
        worker_key = work("api_key_create", agent="worker", label="Disposable Harness MCP discovery")["api_key"]
        setup_profile = d / "mcp-probe.toml"
        setup_profile.touch(mode=0o600)
        setup_env = {**fixture_env, "WORKBOARD_API_KEY": worker_key}

        def inspect(limit=None):
            profile_limit = f"mcp_max_schema_bytes={limit}\n" if limit is not None else ""
            setup_profile.write_text(f"""[agent]
id="workboard-mcp-check"
instructions="This fixture only checks tool discovery."
[provider]
base_url="http://127.0.0.1:{proxy.server_port}/v1"
model={json.dumps(model_name)}
[limits]
max_turns=1
{profile_limit}[[mcp_servers]]
name="workboard"
transport="stdio"
command={json.dumps(wb)}
args=["--db",{json.dumps(str(db))},"mcp"]
env_pass=["WORKBOARD_API_KEY"]
default_approval="deny"
defer_tools=false
tools={{workboard_execute="ask"}}
""")
            run = subprocess.run(
                [harness, "--config", str(setup_profile), "--home", str(home), "run", probe_prompt],
                env=setup_env, text=True, capture_output=True, timeout=25,
            )
            if run.returncode:
                raise RuntimeError("The isolated Harness MCP discovery run failed.")
            events = [json.loads(line) for line in run.stdout.splitlines()]
            return next(event["report"] for event in events if event.get("type") == "mcp_server")

        under_limit = inspect()
        assert not under_limit["tools_exposed"]
        reasons = [row["reason"] for row in under_limit["tools_rejected"] if row["name"] == "workboard_execute"]
        admission = re.fullmatch(
            r"inputSchema exceeds limits\.mcp_max_schema_bytes \((\d+) bytes, configured (\d+) bytes\)",
            reasons[0] if len(reasons) == 1 else "",
        )
        assert admission, "Expected measured schema admission diagnostic"
        schema_bytes, configured = map(int, admission.groups())
        assert schema_bytes > configured
        exact_limit = inspect(schema_bytes)
        assert exact_limit["tools_exposed"] == ["mcp__workboard__workboard_execute"]
        assert len(probe_requests) == 2 and not probe_requests[0].get("tools")
        assert [tool["function"]["name"] for tool in probe_requests[1]["tools"]] == ["mcp__workboard__workboard_execute"]
        assert worker_key not in json.dumps(probe_requests)
        return {"discovered_schema_bytes": schema_bytes, "default_limit_bytes": configured,
                "exact_limit_admitted": True, "credential_absent_from_requests": True}

    try:
        offered = await_url(f"{provider_base}/models")
        if not any(row.get("id") == model_name for row in offered.get("data", [])):
            raise RuntimeError("The supplied local endpoint did not list the selected model.")
        await_url(f"http://127.0.0.1:{board_port}/api/issues/QA-1", {"Authorization":"Bearer "+viewer})
        mcp_check = verify_mcp_schema() if args.verify_mcp else None
        cfg = d/"agent.toml"
        cfg.write_text(f"""[agent]
id="qa"
instructions="You are a deterministic test agent. Use the provided tool exactly as requested. No explanation before a tool call."
[provider]
base_url="http://127.0.0.1:{proxy.server_port}/v1"
model={json.dumps(model_name)}
[grants]
workspace="{workdir}"
tools=["write_file"]
[limits]
max_turns=4
max_tool_calls=2
deadline_secs=90
[goal]
url="http://127.0.0.1:{board_port}"
viewer_key_env="HROAD_BOARD_VIEWER"
project="QA"
epic="QA-1"
created_at={epic["created_at"]}
worker="worker"
""")
        cmd = [harness,"--config",str(cfg),"--home",str(home)]
        env = {**fixture_env, "HROAD_BOARD_VIEWER":viewer}
        with (d/"first.log").open("w") as out:
            cli = subprocess.Popen(cmd+["run", f'Call write_file now with path "result.txt" and content "{expected}". Do not just describe it.'], env=env, stdout=out, stderr=out)
            if not hold_seen.wait(timeout=55):
                raise RuntimeError(f"worker did not reach post-tool boundary: {cli.poll()} {response_observed!r} {(d/'first.log').read_text()[-1500:]}")
            assert (workdir/"result.txt").read_text() == expected
            file = next((home/"agents/qa/sessions").glob("*.jsonl"))
            sid = file.stem
            cli.kill(); cli.wait(timeout=5); cli = None
        def run(args):
            proc = subprocess.run(cmd + args, env=env, text=True, capture_output=True, timeout=20)
            return proc, [json.loads(row) for row in proc.stdout.splitlines()]
        replay, events = run(["run","--session",sid,"Check review"])
        assert replay.returncode != 0 and any(e.get("type") == "goal_status" and e.get("disposition") == "waiting" for e in events), (replay.returncode, events)
        assert len(requests)==2 and len(response_observed)==1
        # The fixture's independent reviewer checks bytes, not the model's claim
        # or a filename. Never send approval for the plausible wrong artifact.
        wrong = d / "wrong" / "result.txt"
        wrong.parent.mkdir()
        wrong.write_text(expected + "\n")
        assert not reviewer_accepts(wrong)
        artifact = workdir / "result.txt"
        assert reviewer_accepts(artifact)

        # Same issue and submission, stale board revision: a real Workboard
        # conflict must leave the review state and revision untouched.
        pending = issue()
        submission_id = proposal["submission"]["id"]
        stale = work("issue_review", actor="reviewer", key="QA-1", expected_error="conflict",
                     expected_revision=pre_submission_revision, submission_id=submission_id,
                     approved=True, note="Stale review control")
        assert stale["message"].startswith("revision mismatch:"), stale
        assert issue()["state"] == "in_review" and issue()["revision"] == pending["revision"]
        work("issue_review", actor="reviewer", key="QA-1", expected_revision=pending["revision"],
             submission_id=submission_id, approved=True,
             note=f"Independently verified fixture artifact SHA-256 {expected_digest}")
        advance("done")
        assert issue()["state"] == "done"

        # Baseline missing case: after the external condition changes, no
        # human sends another prompt. Offline status must not wake the run.
        journal_before_idle = sha256(file)
        time.sleep(idle_seconds)
        idle_status, idle_events = run(["goal-status", sid])
        assert idle_status.returncode == 0 and idle_events[0]["disposition"] == "waiting", idle_events
        assert sha256(file) == journal_before_idle and reviewer_accepts(artifact)
        assert len(requests) == 2 and len(response_observed) == 1
        final, events = run(["run","--session",sid,"Verify review now"])
        assert final.returncode == 0 and any(e.get("disposition") == "verified" for e in events), (final.returncode, events)
        status, event = run(["goal-status",sid])
        assert status.returncode == 0 and event[0]["tools_reserved"]==1 and event[0]["requests_reserved"]==2 and event[0]["disposition"]=="verified", event
        rows = [json.loads(line) for line in file.read_text().splitlines()]
        assert sum(r.get("kind")=="tool_attempt" and r.get("name")=="write_file" for r in rows)==1
        assert sum(r.get("kind")=="goal_disposition" and r.get("disposition")=="verified" for r in rows)==1
        assert len(requests)==2 and len(response_observed)==1
        assert reviewer_accepts(artifact)
        print(json.dumps({
            "source_commit": args.source_commit,
            "input_sha256": {
                "harness": sha256(harness), "workboard": sha256(wb),
                **({"llama_server": sha256(server_bin), "gguf": sha256(gguf)} if server_bin else {}),
                "fixture": sha256(__file__),
            },
            "model": model_name,
            "workboard_mcp": mcp_check,
            "workspace_grants": ["write_file"],
            "limits": {"max_turns": 4, "max_tool_calls": 2, "deadline_secs": 90},
            "artifact_sha256": expected_digest,
            "controls": {"wrong_artifact_rejected_by_fixture_reviewer": True,
                         "stale_revision_rejected_by_workboard": True},
            "no_prompt_observation_seconds": idle_seconds,
            "disposition_without_prompt": idle_events[0]["disposition"],
            "operator_interventions": ["initial_run", "kill_coordinator",
                                       "manual_waiting_check", "manual_completion_check"],
            "writes": 1, "provider_requests": len(requests),
            "real_model_responses": len(response_observed),
            "additional_requests_while_waiting_or_verified": 0,
            "owner": "worker", "reviewer": "reviewer",
            "goal_status": event[0]["disposition"], "coordinator_restarted": True,
        }))
    finally:
        release_hold.set()
        proxy.shutdown()
        if cli is not None and cli.poll() is None:
            cli.kill(); cli.wait(timeout=5)
        for process in (board,model):
            if process is not None and process.poll() is None:
                process.terminate()
                try: process.wait(timeout=5)
                except subprocess.TimeoutExpired: process.kill(); process.wait()
        if model_log is not None:
            model_log.close()

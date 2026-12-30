"""Shared response and HTTP helpers for installed scripted fixtures."""

import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
from threading import Thread

MODEL = "nh6-scripted"
SOCKET_TIMEOUT = 8
WAIT = 8


def tool_call(name, arguments):
    return {"tool_calls": [{"id": name, "type": "function",
                           "function": {"name": name, "arguments": json.dumps(arguments)}}]}


def tool_result(messages, name):
    content, = [m["content"] for m in messages if m.get("tool_call_id") == name]
    return json.loads(content)


def response(message, usage=None):
    result = {"model": MODEL, "choices": [{"message": {"role": "assistant", **message},
              "finish_reason": "tool_calls" if "tool_calls" in message else "stop"}]}
    if usage is not None:
        result["usage"] = usage
    return result


class ScriptedRequestHandler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def setup(self):
        self.request.settimeout(SOCKET_TIMEOUT)
        super().setup()


def run_fixture(description, handler, qualify):
    """Run a CLI fixture with its own loopback peer and private report directory."""
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    with HTTPServer(("127.0.0.1", 0), handler) as peer:
        peer.requests, peer.errors = [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result))
        finally:
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")

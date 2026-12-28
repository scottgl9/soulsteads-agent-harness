"""Pair a local role inspection with a pinned, tool-free workflow."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parent
ROUTE = "b6cd775fe0366a4d4a8d21f65ddb6ad9e1e3a9f33eba0e20445f2c9696c6f989"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, help="tool-free worker TOML")
    parser.add_argument("--harness", default="soulsteads-harness")
    parser.add_argument("--invalid", action="store_true", help="break the role copy")
    args = parser.parse_args()

    # A fresh directory prevents reuse of a receipt from a previous attempt.
    with tempfile.TemporaryDirectory() as folder:
        work = Path(folder).resolve()
        cli = [args.harness, "--home", work / "state"]
        role = Path("teammates/reviewer/AGENT.yaml")
        data = (ROOT.parent.parent / role).read_bytes()
        if args.invalid:
            data += b"\nunsupported_field: true\n"
        (work / role).parent.mkdir(parents=True)
        (work / role).write_bytes(data)

        check = subprocess.run(
            [*cli, "teammates", "inspect", "--root", work / "teammates", "reviewer"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        print(f"teammates inspect exited {check.returncode}", file=sys.stderr)
        log = digest(check.stdout)
        (work / "inspection.log").write_bytes(check.stdout)
        receipt = f"reviewer passed inspection with log {log}\n".encode()
        accepted = check.returncode == 0 and json.loads(check.stdout)["sha256"] == digest(data)
        if accepted:
            (work / "accepted.txt").write_bytes(receipt)

        # Neither the role nor the log enters the model prompts.
        result = subprocess.run(
            [
                *cli, "--config", args.config,
                "workflows", "run", "--root", ROOT, "--route-sha256", ROUTE,
                "--artifact-root", work,
                "--expect-artifact", f"inspection_log=inspection.log={log}",
                "--expect-artifact", f"role_accepted=accepted.txt={digest(receipt)}",
            ],
            stdout=subprocess.PIPE,
        )
        sys.stdout.buffer.write(result.stdout)
        if not accepted or result.returncode:
            return 1
        return 0 if json.loads(result.stdout)["status"] == "completed" else 1


if __name__ == "__main__":
    sys.exit(main())

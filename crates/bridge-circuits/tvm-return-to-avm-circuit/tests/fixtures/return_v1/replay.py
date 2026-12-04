#!/usr/bin/env python3
"""Reproduce the outbound BOC with the full TVM transaction executor."""
import argparse
import base64
import json
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

FIXTURE = Path(__file__).resolve().parent
ADDRESS = "0:" + "44" * 32
MESSAGE_ID = "f9b834d8de4e27951f496d3508b33993f02398b25dacc92c72160308598e9907"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", default="tvm-cli", help="tvm-sdk v3.1.0.an executable")
    parser.add_argument("--sold", help="optionally rebuild with sold gosh_0.80.1")
    args = parser.parse_args()
    cli = shutil.which(args.cli)
    if not cli:
        parser.error(f"Cannot find {args.cli}")
    cli = str(Path(cli).resolve())
    with tempfile.TemporaryDirectory() as temp_dir:
        tmp = Path(temp_dir)
        name = "FixtureEmitter"
        tvc = f"{name}.tvc"
        abi = f"{name}.abi.json"
        if args.sold:
            compiler = shutil.which(args.sold)
            if not compiler:
                parser.error(f"Cannot find {args.sold}")
            src = tmp / f"{name}.sol"
            shutil.copyfile(FIXTURE / src.name, src)
            subprocess.run([str(Path(compiler).resolve()), "--tvm-version", "gosh",
                            "--base-path", ".", src.name, "-o", "."], cwd=tmp, check=True)
            for artifact in (tvc, abi):
                if (tmp / artifact).read_bytes() != (FIXTURE / artifact).read_bytes():
                    raise ValueError(f"{artifact} differs from the compiler capture")
        else:
            for artifact in (tvc, abi):
                shutil.copyfile(FIXTURE / artifact, tmp / artifact)

        def execute(*argv):
            # Use the SDK fallback blockchain configuration. An unreachable
            # loopback address prevents use of a public GraphQL endpoint.
            proc = subprocess.run([cli, "-u", "http://127.0.0.1:1", "-j", *argv],
                                  cwd=tmp, text=True, capture_output=True)
            if proc.returncode:
                raise RuntimeError(proc.stderr or proc.stdout)
            return json.loads(proc.stdout)

        deployed = execute("test", "deploy", tvc, "--abi", abi, "--address", ADDRESS,
                           "--initial_balance", "20000000000", "--now", "1700000000000",
                           "--output", "deploy.log", "-p", "{}")
        if deployed["description"]["exit_code"] != 0:
            raise RuntimeError(f"Local deployment failed: {deployed}")
        result = execute("debug", "message", "--boc", "--addr", f"{name}.boc",
                         "--decode_abi", abi, "--now", "1700000010000", "--update",
                         "--output", "burn.log", str(FIXTURE / "burn-input.boc"))
        trace = (tmp / "burn.log").read_text(encoding="utf-8")
        if not re.search(r"BurnToken\s*\{\s*value: 1000001,\s*key: 3,", trace):
            raise ValueError("Missing burn of 1000001 units of ECC 3")
        if "action_phase: present: success=true, err_code=0" not in trace:
            raise ValueError("Action phase did not succeed")
        if result["description"]["exit_code"] != 0:
            raise ValueError("Compute phase did not succeed")
        message, = result["messages"]
        event = base64.b64decode(message["Message_base64"], validate=True)
        if event != (FIXTURE / "return.boc").read_bytes() or message["id"] != MESSAGE_ID:
            raise ValueError("Executor output differs from the captured external message")
        print(f"Burned 1000001 units of ECC 3 and reproduced {len(event)} bytes, id {MESSAGE_ID}")


if __name__ == "__main__":
    main()

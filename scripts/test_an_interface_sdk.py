"""Test the live AN interface against the deposit relayer's SDK dependency graph."""

import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def main():
    # The root workspace carries the TVM SDK halo2 patches and the shared
    # lockfile, so the interface tests use the same dependency graph as every
    # other bridge package.
    subprocess.run(
        ["cargo", "test", "--locked", "-p", "acki-nacki-interface",
         "--features", "tvm-sdk", "--target-dir",
         os.environ.get("CARGO_TARGET_DIR", ROOT / "target")],
        cwd=ROOT, check=True,
    )


if __name__ == "__main__":
    main()

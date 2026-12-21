"""Test the live AN interface against the deposit relayer's SDK dependency graph."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
RELAYER = ROOT / "crates/deposit-relayer-daemon"
INTERFACE = ROOT / "crates/acki-nacki-interface"


def main():
    # Only the standalone relayers carry the SDK's Halo2 patches. Keep them
    # out of the root workspace and seed resolution from the relayer lockfile.
    root = (ROOT / "Cargo.toml").read_text()
    relayer = (RELAYER / "Cargo.toml").read_text()
    patches = relayer[relayer.index("[patch."):relayer.index("[dev-dependencies]")]
    with tempfile.TemporaryDirectory() as tmp:
        workspace = Path(tmp)
        (workspace / "Cargo.toml").write_text(
            '[workspace]\nresolver = "2"\nmembers = ["interface"]\n'
            + root[root.index("[workspace.package]"):] + "\n" + patches
        )
        shutil.copy(RELAYER / "Cargo.lock", workspace)
        crate = workspace / "interface"
        crate.mkdir()
        shutil.copy(INTERFACE / "Cargo.toml", crate)
        (crate / "src").symlink_to(INTERFACE / "src", target_is_directory=True)
        subprocess.run(
            ["cargo", "test", "--manifest-path", str(workspace / "Cargo.toml"),
             "--features", "tvm-sdk", "--target-dir",
             os.environ.get("CARGO_TARGET_DIR", RELAYER / "target")],
            cwd=ROOT, check=True,
        )


if __name__ == "__main__":
    main()

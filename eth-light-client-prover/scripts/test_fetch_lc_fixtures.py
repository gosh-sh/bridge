#!/usr/bin/env python3
"""Offline regression tests for beacon fixture capture."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
EXPECTED = "0x6e28e9848a5a8d60d63b329c62f366d05268b087ce9c6a47b76416bc60da174b"


class FixtureFetcherTest(unittest.TestCase):
    def test_bootstrap_is_for_finalized_header(self):
        # The independent expected root is the canonical Beacon REST root for
        # the committed finalized header, slot 15036000. Its parent is distinct.
        fixture = ROOT / "fixtures/mainnet/finality_update.json"
        header = json.loads(fixture.read_text())["data"]["finalized_header"]["beacon"]
        self.assertNotEqual(header["parent_root"], EXPECTED)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "scripts"
            scripts.mkdir()
            for name in ["fetch_lc_fixtures.sh", "beacon_header_root.py"]:
                source = ROOT / "scripts" / name
                if source.exists():
                    shutil.copyfile(source, scripts / name)
            tools = root / "tools"
            tools.mkdir()
            (tools / "curl").write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
url = next(x for x in args if x.startswith('https://'))
out = Path(args[args.index('-o') + 1])
if url.endswith('/finality_update'):
    out.write_bytes(Path(os.environ['TEST_FINALITY_FIXTURE']).read_bytes())
elif '/updates?' in url:
    out.write_text('[]')
elif url.endswith('/bootstrap/' + os.environ['TEST_FINALIZED_ROOT']):
    out.write_text(json.dumps({'data': {'root': os.environ['TEST_FINALIZED_ROOT']}}))
else:
    sys.exit(22)
""")
            (tools / "jq").write_text("""#!/usr/bin/env python3
import json, sys
from pathlib import Path
query = next(x for x in sys.argv[1:] if x.startswith('.'))
value = json.loads(Path(sys.argv[-1]).read_text())
for part in query[1:].split('.'):
    value = value[part]
print(value)
""")
            for tool in tools.iterdir():
                tool.chmod(0o755)
            env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
                       TEST_FINALITY_FIXTURE=str(fixture), TEST_FINALIZED_ROOT=EXPECTED)
            run = subprocess.run(["bash", str(scripts / "fetch_lc_fixtures.sh"),
                                  "mainnet", "https://fixture.invalid"],
                                 env=env, capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stderr)
            bootstrap = root / "fixtures/mainnet/bootstrap.json"
            self.assertTrue(bootstrap.is_file(), "The finalized-header bootstrap was not captured")
            self.assertEqual(json.loads(bootstrap.read_text())["data"]["root"], EXPECTED)


class BeaconHeaderRootTest(unittest.TestCase):
    def helper(self):
        spec = importlib.util.spec_from_file_location("beacon_header_root", ROOT / "scripts/beacon_header_root.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module.beacon_header_root

    def header(self):
        return json.loads((ROOT / "fixtures/mainnet/finality_update.json").read_text())["data"]["finalized_header"]["beacon"]

    def test_matches_independent_canonical_beacon_root(self):
        self.assertEqual(self.helper()(self.header()), EXPECTED)

    def test_rejects_non_root_sized_field(self):
        header = self.header()
        header["state_root"] = "0x" + "00" * 31
        with self.assertRaises(ValueError):
            self.helper()(header)

    def test_rejects_slot_outside_uint64(self):
        header = self.header()
        header["slot"] = str(1 << 64)
        with self.assertRaises(ValueError):
            self.helper()(header)


if __name__ == "__main__":
    unittest.main()

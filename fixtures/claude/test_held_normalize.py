"""Check host-path scrubbing without needing the private capture source."""

import runpy
import unittest
from pathlib import Path


class NormalizePaths(unittest.TestCase):
    def test_host_paths_use_consistent_fixture_placeholders(self) -> None:
        normalize = runpy.run_path(str(Path(__file__).with_name("held-normalize.py")))
        norm = normalize["Norm"]([])
        for path in ["/" + "home/fixture-owner/project", "/" + "Users/fixture-owner/project"]:
            self.assertEqual(norm.string(path), "/tmp/rhand-fixture/work")
        self.assertEqual(norm.string("/tmp/claude-2345/task"), "/tmp/claude-uid/work")
        self.assertEqual(norm.string("/work/cx"), "/work/cx")
        self.assertIn("/tmp/rhand-fixture/cc.sock", normalize["INIT_BULK"].values())


if __name__ == "__main__":
    unittest.main()

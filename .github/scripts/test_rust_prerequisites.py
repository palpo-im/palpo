from pathlib import Path
import re
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]


class RustPrerequisites(unittest.TestCase):
    def test_setup_guides_follow_workspace_minimum(self):
        with (ROOT / "Cargo.toml").open("rb") as manifest:
            minimum = tomllib.load(manifest)["workspace"]["package"]["rust-version"]
        for name in ("README.md", "README.zh.md", "CONTRIBUTING.md"):
            with self.subTest(guide=name):
                guide = (ROOT / name).read_text(encoding="utf-8")
                requirements = re.findall(r"^- (?:\*\*)?Rust (\d+(?:\.\d+)+)", guide, re.M)
                self.assertEqual(requirements, [minimum])
                if name.startswith("README"):
                    self.assertIn(f"/badge/rust-{minimum}%2B-", guide)

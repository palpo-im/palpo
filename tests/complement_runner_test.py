"""Offline regression checks for the Bash entry points used by Complement CI."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent
FIXTURE = ROOT / "complement"
if os.name == "nt":
    BASH = Path(shutil.which("git")).parents[1] / "bin/bash.exe"
    if not BASH.is_file():
        BASH = None
else:
    BASH = shutil.which("bash")


@unittest.skipUnless(BASH, "needs Bash")
class RunnerTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def shell(self, script, *args):
        return subprocess.run(
            [BASH, "-c", "set -euo pipefail\n" + script, "test", *args],
            cwd=self.root, capture_output=True, text=True, timeout=90,
        )

    def run_suite(self, go_status=0, tee_status=0):
        script = """
            go() { echo fixture-output; return "$go_status"; }
            tee() { cat > "$1"; return "$tee_status"; }
            go_status=$1
            tee_status=$2
            source "$3" . raw.jsonl status fixture-image
        """
        result = self.shell(script, str(go_status), str(tee_status), (FIXTURE / "run.sh").as_posix())
        self.assertEqual((self.root / "raw.jsonl").read_text(), "fixture-output\n")
        self.assertEqual(int((self.root / "status").read_text()), result.returncode)
        return result.returncode

    def test_runner_records_success_and_both_failure_modes(self):
        self.assertEqual(self.run_suite(), 0)
        self.assertEqual(self.run_suite(go_status=7), 7)
        self.assertEqual(self.run_suite(tee_status=9), 9)
        self.assertEqual(self.run_suite(go_status=7, tee_status=9), 9)

    @unittest.skipUnless(shutil.which("jq"), "needs jq")
    def test_preparation_uses_a_private_checkout_and_records_the_patched_tree(self):
        # Use tiny sequential patches so a reordering is observable without a network clone.
        shutil.copytree(FIXTURE, self.root / "fixture")
        cases = self.root / "upstream/tests/csapi"
        cases.mkdir(parents=True)
        file = cases / "example"
        file.write_bytes(b"0\n")
        init = self.shell("""
            cd upstream
            git init -q
            git add tests
            git -c user.email=test@example.org -c user.name=Tester -c commit.gpgSign=false commit -qm init
            git rev-parse HEAD
        """)
        self.assertEqual(init.returncode, 0, init.stderr)
        revision = init.stdout.strip()
        (self.root / "fixture/suite-baseline.json").write_text(
            json.dumps({"complement_revision": revision})
        )
        names = ["registration-uiaa", "public-rooms-pagination", "device-list-query-keys",
                 "device-list-signed-keys", "restricted-join-power-levels"]
        for i, name in enumerate(names):
            (self.root / f"fixture/patches/{name}.patch").write_bytes(
                ("--- a/tests/csapi/example\n+++ b/tests/csapi/example\n"
                 f"@@ -1 +1 @@\n-{i}\n+{i+1}\n").encode()
            )

        file.write_bytes(b"local edits\n")
        script = """
            go() { :; }
            source fixture/prepare.sh
            prepare_local_complement upstream evidence
            test "$(cat "$COMPLEMENT_SRC/tests/csapi/example")" = 5
            test -f "$COMPLEMENT_SRC/tests/csapi/public_rooms_pagination_test.go"
            grep -Fx "complement_patched_tree=$(git -C "$COMPLEMENT_SRC" write-tree)" evidence
        """
        result = self.shell(script)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(file.read_bytes(), b"local edits\n")
        self.assertIn(revision, (self.root / "evidence").read_text())
        (self.root / "fixture/patches/registration-uiaa.patch").unlink()
        self.assertNotEqual(self.shell(script).returncode, 0)
        self.assertEqual(file.read_bytes(), b"local edits\n")


if __name__ == "__main__":
    unittest.main()

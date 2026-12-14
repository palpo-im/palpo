import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import images


def release(name, pre=False, draft=False):
    return dict(tag_name=name, prerelease=pre, draft=draft, id=42)


class ImagePolicyTests(unittest.TestCase):
    def test_matrix(self):
        for name, history, latest, expected in [
            ("v0.2.0", [], "v0.2.0", "0.2.0 0.2 latest"),
            ("v1.2.3", ["v1.2.3"], "v1.2.3", "1.2.3 1.2 1 latest"),
            ("v1.1.1", ["v1.2.0"], "v1.1.1", "1.1.1 1.1"),
            ("1.2.9", ["v1.2.10"], "1.2.9", "1.2.9"),
            ("v1.10.0", ["v1.9.0"], "v1.9.0", "1.10.0 1.10 1"),
            ("v1.2.3", ["v2.0.0"], "v2.0.0", "1.2.3 1.2 1"),
            ("v1.2.0-rc.1", [], None, "1.2.0-rc.1"),
            ("v1.2.0+build.5", [], None, "1.2.0_build.5 1.2 1"),
            ("v01.2.3", [], None, "v01.2.3"),
            ("nightly", [], None, "nightly"),
            ("latest", [], None, "release-latest"),
        ]:
            with self.subTest(name=name):
                records = [release(n) for n in history]
                records += [release("v8.0.0", pre=True), release("v9.0.0", draft=True),
                            release("v9.9.9-beta.2"), release("other")]
                actual = images.tags("abcdef0", "", release(name), records, latest)
                self.assertCountEqual(actual, expected.split() + ["sha-abcdef0"])
        self.assertEqual(images.tags("abcdef0", "", release("v1.2.3", pre=True)),
                         ["1.2.3", "sha-abcdef0"])

    def test_snapshots(self):
        for branch, expected in [("main", "edge main"), ("release/1.x", "release-1.x"),
                                 ("latest", "branch-latest"), ("1.2", "branch-1.2"),
                                 ("1.2.3", "branch-1.2.3"), ("edge", "branch-edge")]:
            self.assertEqual(images.tags("123abcd", branch), expected.split() + ["sha-123abcd"])

    @patch("images.api")
    def test_resolve_annotated_tag_and_reject_draft(self, api):
        api.side_effect = [release("v1"), {"ref": "refs/tags/v1", "object": {
            "sha": "b" * 40, "type": "tag"}},
            {"object": {"type": "commit", "sha": "a" * 40}}, release("v1", draft=True)]
        self.assertEqual(images.resolve("v1")[1], "a" * 40)
        with self.assertRaises(ValueError):
            images.resolve("v1")

    @patch.dict(os.environ, RELEASE_TAG="v1.2.3", SHORT="abcdef0", REVISION="a" * 40)
    @patch("images.output")
    @patch("images.resolve", return_value=(release("v1.2.3"), "a" * 40))
    @patch("images.api")
    def test_pagination_and_moved_tag(self, api, resolve, output):
        api.side_effect = [release("v1.2.3"), [[], [release("v1.2.4")]], None]
        images.plan()
        api.assert_called_with("releases?per_page=100", "--paginate", "--slurp")
        output.assert_called_with(tags="1.2.3 sha-abcdef0")
        resolve.return_value = (release("v1.2.3"), "b" * 40)
        with self.assertRaises(ValueError):
            images.plan()

    @patch.dict(os.environ, RELEASE_TAG="", SHORT="abcdef0", GITHUB_REF_NAME="main",
                GITHUB_REPOSITORY="palpo-im/palpo")
    @patch("images.output")
    @patch("images.summary")
    @patch("subprocess.run")
    def test_legacy_inspection_only_on_404(self, run, summary, output):
        run.side_effect = [subprocess.CompletedProcess([], 1, "", "gh: Not Found (HTTP 404)"),
                           subprocess.CompletedProcess([], 0), subprocess.CompletedProcess([], 0),
                           subprocess.CompletedProcess([], 1, "", "HTTP 403")]
        with patch("builtins.print") as log:
            images.plan()
            self.assertEqual(summary.call_count, 2)
            self.assertTrue(all(c.args[0].startswith("::warning::") for c in log.call_args_list))
        self.assertEqual([c.args[0][-1] for c in run.call_args_list[1:]],
                         [images.GHCR + ":latest", images.HUB + ":latest"])
        with self.assertRaises(RuntimeError):
            images.plan()

    def test_notes_preserve_text_and_are_idempotent(self):
        body = images.update("Changes", "old") + "\nFooter"
        updated = images.update(body, "new")
        self.assertEqual(updated, images.update(updated, "new"))
        self.assertTrue(updated.startswith("Changes"))
        self.assertTrue(updated.endswith("Footer"))
        self.assertNotIn("old", updated)
        with self.assertRaises(ValueError):
            images.update("<!-- palpo-docker-images:start -->", "new")

    def test_events_and_credentials(self):
        workflow = (Path(__file__).parents[1] / "workflows/release-docker-images.yml").read_text()
        events, jobs = workflow.split("jobs:", 1)
        self.assertNotIn("tags:", events)
        self.assertIn("types: [published]", events)
        pr, publishing = jobs.split("  prepare:", 1)
        self.assertIn("push: false", pr)
        self.assertIn("--version", pr)
        self.assertNotIn("login-action", pr)
        self.assertNotIn("secrets.", pr)
        for step in publishing.split("      - uses: docker/login-action@v4")[1:]:
            login = step.split("      - ", 1)[0]
            if "registry: ghcr.io" not in login:
                self.assertIn("env.RELEASE_TAG != ''", login)
                self.assertIn("secrets.DOCKERHUB_USERNAME", login)
                self.assertIn("secrets.DOCKERHUB_TOKEN", login)

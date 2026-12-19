#!/usr/bin/env python3
"""Tests for publish_gitops.py, run as a program against a fake flux."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
GITOPS = SCRIPTS.parent / "gitops"
REGISTRY = "oci://ghcr.io/waddle-social/waddle"
DIGEST = "sha256:" + "a1" * 32

# Records each call and keeps a copy of the directory it was asked to push.
# Like the real flux, prints the JSON report on stdout and progress on stderr.
FAKE_FLUX = """#!{python}
import json, os, pathlib, shutil, sys
log = pathlib.Path(os.environ["FAKE_FLUX_LOG"])
calls = json.loads(log.read_text()) if log.exists() else []
flags = dict(a[2:].split("=", 1) for a in sys.argv[1:] if a.startswith("--") and "=" in a)
shutil.copytree(flags["path"], log.parent / f"pushed-{{len(calls)}}")
calls.append(sys.argv[1:])
log.write_text(json.dumps(calls))
print("pushing artifact", file=sys.stderr)
if os.environ.get("FAKE_FLUX_FAIL") in sys.argv[3]:
    sys.exit(1)
if flags.get("output") == "json":
    print(os.environ["FAKE_FLUX_REPORT"])
"""


def contents(tree):
    return {path.relative_to(tree): path.read_bytes() for path in tree.rglob("*") if path.is_file()}


class PublishGitopsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.gitops = self.root / "gitops"
        shutil.copytree(GITOPS, self.gitops)
        fake = self.root / "bin" / "flux"
        fake.parent.mkdir()
        fake.write_text(FAKE_FLUX.format(python=sys.executable))
        fake.chmod(0o755)

    def publish(self, report=None, fail="nothing fails"):
        report = {"digest": DIGEST} if report is None else report
        return subprocess.run(
            [sys.executable, SCRIPTS / "publish_gitops.py", self.gitops,
             "--source", "https://example.test/repo.git", "--revision", "abc1234"],
            env={**os.environ, "PATH": f"{self.root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                 "FAKE_FLUX_LOG": str(self.root / "calls.json"),
                 "FAKE_FLUX_REPORT": json.dumps(report), "FAKE_FLUX_FAIL": fail},
            capture_output=True, text=True)

    def pushes(self):
        log = self.root / "calls.json"
        return [call[2] for call in json.loads(log.read_text())] if log.exists() else []

    def test_the_root_bundle_pins_the_sfu_bundle_it_was_published_with(self):
        result = self.publish()

        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual([f"{REGISTRY}/gitops-livekit-sfu:latest", f"{REGISTRY}/gitops:latest"], self.pushes())
        source = (self.root / "pushed-1" / "livekit-sfu-source.yaml").read_text()
        self.assertIn(f"  ref:\n    tag: latest\n    digest: {DIGEST}\n", source)

    def test_without_a_digest_to_pin_the_root_bundle_is_not_published(self):
        for report in ({}, {"digest": ""}, {"digest": "latest"}):
            with self.subTest(report=report):
                result = self.publish(report)

                self.assertNotEqual(0, result.returncode)
                self.assertIn("no digest for gitops-livekit-sfu", result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertNotIn(f"{REGISTRY}/gitops:latest", self.pushes())

    def test_a_failed_sfu_push_stops_before_the_root_bundle(self):
        result = self.publish(fail="gitops-livekit-sfu")

        self.assertNotEqual(0, result.returncode)
        self.assertEqual([f"{REGISTRY}/gitops-livekit-sfu:latest"], self.pushes())

    def test_only_the_published_copy_is_changed(self):
        self.publish()

        published, committed = contents(self.root / "pushed-1"), contents(GITOPS)
        self.assertEqual(committed.keys(), published.keys())
        changed = [str(path) for path in committed if published[path] != committed[path]]
        self.assertEqual(["livekit-sfu-source.yaml"], changed)
        self.assertEqual(committed, contents(self.gitops))


if __name__ == "__main__":
    unittest.main()

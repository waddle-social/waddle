#!/usr/bin/env python3
"""Unit tests for the waddle-next operator rollout gate."""

from datetime import datetime, timedelta, timezone
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import operator_rollout_gate as gate  # noqa: E402

A = "a" * 40
B = "b" * 40
NOW = datetime(2026, 11, 28, 15, 0, tzinfo=timezone.utc)


def published(revision, minutes_ago):
    return {
        gate.REVISION: revision,
        gate.CREATED: (NOW - timedelta(minutes=minutes_ago)).strftime("%Y-%m-%dT%H:%M:%SZ"),
    }


class ParseTest(unittest.TestCase):
    def test_revision_needs_a_full_commit(self):
        self.assertEqual(A, gate.parse_revision(f"main@sha1:{A}"))
        for value in (None, "", A, f"main@sha1:{A[:12]}", f"main@sha256:{A}", "abc1234"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                gate.parse_revision(value)

    def test_created_needs_a_time_zone(self):
        self.assertEqual(NOW, gate.parse_created("2026-11-28T15:00:00Z"))
        for value in (None, "", "2026-11-28T15:00:00", "yesterday"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                gate.parse_created(value)


class EvaluateTest(unittest.TestCase):
    def evaluate(self, annotations, required=A, ancestors=((A, A), (A, B))):
        return gate.evaluate(annotations, required, NOW, 600, lambda x, y: (x, y) in ancestors)[0]

    def test_waits_for_a_missing_or_unusable_artifact(self):
        self.assertFalse(self.evaluate(None))
        self.assertFalse(self.evaluate({}))
        self.assertFalse(self.evaluate({gate.REVISION: f"main@sha1:{A}"}))

    def test_waits_until_the_artifact_contains_the_operator_change(self):
        self.assertFalse(self.evaluate(published(f"main@sha1:{B}", 60), ancestors=()))
        self.assertTrue(self.evaluate(published(f"main@sha1:{A}", 60)))
        # A later operator build contains the change too.
        self.assertTrue(self.evaluate(published(f"main@sha1:{B}", 60)))

    def test_waits_for_flux_to_fetch_a_fresh_artifact(self):
        self.assertFalse(self.evaluate(published(f"main@sha1:{A}", 9)))
        self.assertTrue(self.evaluate(published(f"main@sha1:{A}", 10)))

    def test_no_operator_change_needs_only_a_settled_artifact(self):
        self.assertTrue(self.evaluate(published(f"main@sha1:{B}", 60), required=None, ancestors=()))
        self.assertFalse(self.evaluate(None, required=None))


class ArgumentTest(unittest.TestCase):
    def test_artifact_reference_cannot_be_an_oras_option(self):
        reference = "ghcr.io/waddle-social/waddle/gitops-waddle-operator:latest"
        self.assertEqual(reference, gate.artifact_reference(reference))
        for value in ("", "--plain-http", "-o", "a b", "a\nb"):
            with self.assertRaises(gate.argparse.ArgumentTypeError):
                gate.artifact_reference(value)


class GitTest(unittest.TestCase):
    def test_last_change_and_ancestry_follow_history(self):
        with tempfile.TemporaryDirectory() as directory:
            environment = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull)

            def run(*arguments):
                return subprocess.run(
                    ["git", "-C", directory, "-c", "user.name=t", "-c", "user.email=t@t", *arguments],
                    check=True, capture_output=True, text=True, env=environment,
                ).stdout.strip()

            def commit(path):
                file = Path(directory) / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(path)
                run("add", "-A")
                run("commit", "-qm", path)
                return run("rev-parse", "HEAD")

            run("init", "-q", "-b", "main")
            commit("README")
            operator_change = commit("operator/crates/lib.rs")
            server_change = commit("server/src/main.rs")
            cwd = os.getcwd()
            # The paths are repository-relative wherever the gate runs.
            os.chdir(Path(directory) / "server")
            try:
                self.assertEqual(operator_change, gate.last_change(["operator/crates", "operator/Cargo.toml"]))
                self.assertIsNone(gate.last_change(["operator/Cargo.toml"]))
                self.assertTrue(gate.is_ancestor(operator_change, server_change))
                self.assertTrue(gate.is_ancestor(operator_change, operator_change))
                self.assertFalse(gate.is_ancestor(server_change, operator_change))
            finally:
                os.chdir(cwd)


if __name__ == "__main__":
    unittest.main()

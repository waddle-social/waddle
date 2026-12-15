"""Exercise the publisher with real Helm packages and an isolated registry stub."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tarfile
import unittest


class ChartPublication(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name)
        self.chart = self.root / "charts/livekit-sfu"
        self.chart.mkdir(parents=True)
        (self.chart / "Chart.yaml").write_text("apiVersion: v2\nname: livekit-sfu\nversion: 0.4.0\n")
        (self.chart / "values.yaml").write_text("port: 8080\n")
        subprocess.run(["helm", "package", str(self.chart)], cwd=self.root, check=True, stdout=subprocess.DEVNULL)
        # Force package metadata to differ even when both builds run within a second.
        original = self.root / "livekit-sfu-0.4.0.tgz"
        original.rename(self.root / "original.tgz")
        with tarfile.open(self.root / "original.tgz") as source, tarfile.open(original, "w:gz") as target:
            for member in source:
                member.mtime = 1
                target.addfile(member, source.extractfile(member))
        self.stub("oras", """
            test "$1 $2" = "repo tags"
            test "$SCENARIO" != unavailable || exit 1
            echo 0.3.9
            if test "$SCENARIO" != new; then echo 0.4.0; fi
        """)
        self.stub("helm", """
            case "$1" in
              registry) cat >/dev/null ;;
              package) exec "$REAL_HELM" "$@" ;;
              pull)
                test "$SCENARIO" != denied || exit 1
                cp livekit-sfu-0.4.0.tgz "$6/" ;;
              push) cp "$2" pushed.tgz ;;
              *) exit 2 ;;
            esac
        """)

    def stub(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/sh\nset -eu\n" + body)
        path.chmod(0o755)

    def publish(self, scenario):
        env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}", REAL_HELM=shutil.which("helm"),
                   SCENARIO=scenario, CI_GITHUB_ACTOR="test", CI_GITHUB_TOKEN="test")
        return subprocess.run(["python3", str(Path(__file__).with_name("publish_livekit_chart.py").resolve())],
                              env=env, cwd=self.root, text=True, capture_output=True)

    def test_refuses_different_content_under_existing_tag(self):
        (self.chart / "values.yaml").write_text("port: 8081\n")
        result = self.publish("existing")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("values.yaml", result.stderr)
        self.assertFalse((self.root / "pushed.tgz").exists())

    def test_only_a_new_tag_is_pushed(self):
        for scenario in ("existing", "denied", "unavailable", "new"):
            with self.subTest(scenario=scenario):
                result = self.publish(scenario)
                self.assertEqual(result.returncode == 0, scenario in ("new", "existing"), result.stderr)
                self.assertEqual((self.root / "pushed.tgz").exists(), scenario == "new")

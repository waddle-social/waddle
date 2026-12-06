#!/usr/bin/env python3
"""Unit tests for the published-substitutions gate."""

import io
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_published_substitutions as gate  # noqa: E402

GOOD = "sha256:" + "1" * 64
ZERO = "sha256:" + "0" * 64


def configmap(**data):
    lines = "".join(f"  {k}: {v}\n" for k, v in data.items())
    return (
        "apiVersion: v1\nkind: ConfigMap\nmetadata:\n"
        "  name: waddle-next-server-image\n  namespace: flux-system\n"
        f"data:\n{lines}"
    )


class GateTest(unittest.TestCase):
    def run_gate(self, manifest, published):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "gitops").mkdir()
            (root / "gitops" / "a.yaml").write_text(manifest)
            (root / "published.yaml").write_text(published)
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                code = gate.main(["x", str(root / "gitops"), str(root / "published.yaml")])
            return code, err.getvalue()

    def test_all_keys_present_passes(self):
        code, _ = self.run_gate("digest: ${WADDLE_NEXT_A}\nsha: ${WADDLE_NEXT_B}\n", configmap(WADDLE_NEXT_A=GOOD, WADDLE_NEXT_B='"' + "2" * 40 + '"'))
        self.assertEqual(0, code)

    def test_missing_key_fails_naming_it(self):
        code, err = self.run_gate("a: ${WADDLE_NEXT_A}\nb: ${WADDLE_NEXT_EXT_GITHUB_DIGEST}\n", configmap(WADDLE_NEXT_A=GOOD))
        self.assertEqual(1, code)
        self.assertIn("WADDLE_NEXT_EXT_GITHUB_DIGEST is missing", err)
        self.assertNotIn("WADDLE_NEXT_A ", err)
        self.assertIn("publishWaddleNextServerImage", err)

    def test_placeholder_fails(self):
        code, err = self.run_gate("a: ${WADDLE_NEXT_A}\nb: ${WADDLE_NEXT_B}\n", configmap(WADDLE_NEXT_A=ZERO, WADDLE_NEXT_B='"' + "0" * 40 + '"'))
        self.assertEqual(1, code)
        self.assertIn("WADDLE_NEXT_A is an all-zero placeholder", err)
        self.assertIn("WADDLE_NEXT_B is an all-zero placeholder", err)

    def test_empty_fails(self):
        code, err = self.run_gate("a: ${WADDLE_NEXT_A}\nb: ${WADDLE_NEXT_B}\n", configmap(WADDLE_NEXT_A='""', WADDLE_NEXT_B=""))
        self.assertEqual(1, code)
        self.assertIn("WADDLE_NEXT_A is empty", err)
        self.assertIn("WADDLE_NEXT_B is empty", err)

    def test_default_form_is_exempt(self):
        code, _ = self.run_gate("a: ${WADDLE_NEXT_A:-x}\nb: ${WADDLE_NEXT_B-y}\n", configmap(WADDLE_NEXT_C=GOOD))
        self.assertEqual(0, code)

    def test_other_variables_comments_and_escapes_ignored(self):
        manifest = "a: ${OTHER}\n# ${WADDLE_NEXT_C}\nb: $${WADDLE_NEXT_D}\n"
        code, _ = self.run_gate(manifest, configmap(WADDLE_NEXT_A=GOOD))
        self.assertEqual(0, code)

    def test_unreadable_published_configmap_fails(self):
        code, err = self.run_gate("a: ${WADDLE_NEXT_A}\n", "kind: Other\nmetadata:\n  name: nope\n")
        self.assertEqual(1, code)
        self.assertIn("cannot read published ConfigMap", err)

    def test_directory_of_extracted_artifact(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "g").mkdir()
            (root / "g" / "a.yaml").write_text("a: ${WADDLE_NEXT_A}\n")
            (root / "art").mkdir()
            (root / "art" / "kustomization.yaml").write_text("kind: Kustomization\n")
            (root / "art" / "configmap.yaml").write_text(configmap(WADDLE_NEXT_A=GOOD))
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                code = gate.main(["x", str(root / "g"), str(root / "art")])
            self.assertEqual(0, code)

    def test_real_gitops_tree_against_template_flags_placeholders(self):
        base = Path(__file__).resolve().parent.parent / "gitops"
        template = base / "waddle-next-server-image" / "configmap.yaml"
        required = gate.referenced_variables(base / "waddle-next")
        self.assertIn("WADDLE_NEXT_EXT_GITHUB_DIGEST", required)
        problems = gate.find_problems(required, gate.load_published(template))
        self.assertEqual(sorted(required), sorted(n for n, _ in problems))


if __name__ == "__main__":
    unittest.main()

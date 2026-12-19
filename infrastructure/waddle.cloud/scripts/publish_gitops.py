#!/usr/bin/env python3
"""Publish the GitOps bundles, the root bundle pinning the SFU's by digest.

The SFU bundle (gitops/livekit-sfu) goes first. Its digest is written into the
SFU source of a staged copy of the root bundle, which goes second, so the
cluster moves to a new SFU bundle only with the root bundle of the same
commit. The committed source keeps `tag: latest`: a digest committed here
would have to be bumped for every change. Flux uses the digest when a source
has both.

Usage:
  publish_gitops.py GITOPS_DIR --source URL --revision REVISION

Needs flux and yq, and a registry login.
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

REGISTRY = "oci://ghcr.io/waddle-social/waddle"
SFU_SOURCE = "livekit-sfu-source.yaml"


def push(name, path, source, revision):
    """Push `path` as the `latest` of bundle `name` and return its digest."""
    report = subprocess.run(
        ["flux", "push", "artifact", f"{REGISTRY}/{name}:latest", f"--path={path}",
         f"--source={source}", f"--revision={revision}", "--output=json"],
        check=True, stdout=subprocess.PIPE, text=True).stdout
    digest = json.loads(report).get("digest", "")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise SystemExit(f"flux reported no digest for {name}: {report.strip()}")
    return digest


def publish(gitops, source, revision):
    digest = push("gitops-livekit-sfu", gitops / "livekit-sfu", source, revision)
    with tempfile.TemporaryDirectory() as workspace:
        stage = Path(workspace) / "gitops"
        shutil.copytree(gitops, stage)
        subprocess.run(["yq", "-i", ".spec.ref.digest = strenv(DIGEST)", stage / SFU_SOURCE],
                       env={**os.environ, "DIGEST": digest}, check=True)
        push("gitops", stage, source, revision)
    print(f"Published gitops, pinning gitops-livekit-sfu@{digest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("gitops", type=Path)
    parser.add_argument("--source", required=True)
    parser.add_argument("--revision", required=True)
    publish(**vars(parser.parse_args()))

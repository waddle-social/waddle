"""Publish a new chart version or verify the complete existing package."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile


REGISTRY = "ghcr.io/waddle-social/waddle/charts"
CHART = "livekit-sfu"


def contents(path):
    # Helm records packaging timestamps. Compare files by name and bytes,
    # ignoring archive metadata and order without extracting registry paths.
    files = {}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive:
            if not member.isfile() or member.name in files:
                raise SystemExit(f"Unexpected or duplicate chart entry {member.name}")
            with archive.extractfile(member) as stream:
                files[member.name] = hashlib.sha256(stream.read()).digest()
    return files


def publish(directory):
    subprocess.run(["helm", "package", f"charts/{CHART}", "-d", directory], check=True)
    package, = directory.glob("*.tgz")
    match = re.fullmatch(r"livekit-sfu-(\d+\.\d+\.\d+[a-zA-Z0-9.+-]*)\.tgz", package.name)
    if not match:
        raise SystemExit(f"Unexpected chart package {package.name}")
    version = match[1]

    config = directory / "registry.json"
    os.environ["HELM_REGISTRY_CONFIG"] = str(config)
    subprocess.run(["helm", "registry", "login", "ghcr.io", "--username", os.environ["CI_GITHUB_ACTOR"],
                    "--password-stdin"], input=os.environ["CI_GITHUB_TOKEN"], text=True, check=True)
    # Only a successful listing can establish absence. Never infer it from
    # a failed pull, which may reflect an auth or connectivity failure.
    tags = subprocess.check_output(["oras", "repo", "tags", "--registry-config", config,
                                    f"{REGISTRY}/{CHART}"], text=True)
    # Helm stores SemVer build metadata with an underscore in OCI tags.
    if version.replace("+", "_") not in tags.splitlines():
        subprocess.run(["helm", "push", package, f"oci://{REGISTRY}"], check=True)
        return

    remote = directory / "published"
    remote.mkdir()
    subprocess.run(["helm", "pull", f"oci://{REGISTRY}/{CHART}", "--version", version,
                    "--destination", remote], check=True)
    local_files = contents(package)
    published_files = contents(remote / package.name)
    changed = sorted(name for name in local_files.keys() | published_files.keys()
                     if local_files.get(name) != published_files.get(name))
    if changed:
        raise SystemExit(f"LiveKit chart {version} already differs. Bump Chart.yaml. Changed files: {changed}")
    print(f"LiveKit chart {version} has identical content. Nothing to publish.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as workspace:
        publish(Path(workspace))

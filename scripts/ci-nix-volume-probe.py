#!/usr/bin/env python3
"""Shared helpers for the Nix volume benchmarks: Nix queries, log parsing, and reporting."""

import json
import re
import subprocess
from pathlib import Path

# The one-file mutation applied by the changed-crate benchmarks.
EDIT_FILE = Path("server/crates/waddle-server/src/lib.rs")

_STORE_NAME = re.compile(r"^\s+/nix/store/[a-z0-9]{32}-(\S+)$")
_CHECKED = re.compile(r"^(\S+?)>\s+(?:Checking|Compiling)\s+(\S+) v\S+ \(/build/source/(?:[^)]*/)?([^/)]+)\)")


def evaluate(attribute):
    """Return the store path of a flake output without building it."""
    return subprocess.check_output(
        ["nix", "eval", "--raw", f".#{attribute}.outPath"], text=True
    ).strip()


def parse_dry_run(text):
    """Split `nix build --dry-run` output into derivations to build and paths to fetch."""
    plan = {"built": [], "fetched": []}
    section = None
    for line in text.splitlines():
        if re.match(r"^these .*derivations? will be built", line):
            section = "built"
        elif re.match(r"^these .*paths? will be fetched", line):
            section = "fetched"
        elif (match := _STORE_NAME.match(line)) and section:
            plan[section].append(match[1])
        else:
            section = None
    return plan


def checked_members(log):
    """Group workspace members compiled in a build log by the derivation that compiled them."""
    members = {}
    for line in log.splitlines():
        if match := _CHECKED.match(line):
            members.setdefault(match[1], set()).add(match[3])
    return {derivation: sorted(names) for derivation, names in members.items()}


def render(rows):
    """Render probe rows as a Markdown table."""
    lines = [
        "| Phase | Volume | Store paths | Deps | Base | XMPP | Planned builds | Members | Build seconds | Result |",
        "|---|---|---:|---|---|---|---:|---|---:|---|",
    ]

    def hit(targets, name):
        return "hit" if targets.get(name, {}).get("present") else "miss"

    for row in rows:
        volume, probe = row.get("volume"), row["probe"]
        targets = probe.get("targets", {})
        members = sorted({name for names in probe.get("members", {}).values() for name in names})
        lines.append(
            "| " + " | ".join([
                probe["phase"],
                "yes" if volume else "no",
                str(volume["store_paths"]) if volume else "—",
                hit(targets, "deps"),
                hit(targets, "layer-base"),
                hit(targets, "layer-xmpp"),
                str(len(probe.get("plan", {}).get("built", []))),
                ", ".join(members) or "—",
                str(probe["build_seconds"]) if "build_seconds" in probe else "—",
                "ok" if probe.get("build_success") else "FAILED",
            ]) + " |"
        )
    return "\n".join(lines) + "\n"


def write(directory, name, data):
    path = Path(directory) / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    return path


def read(path):
    return json.loads(Path(path).read_text())

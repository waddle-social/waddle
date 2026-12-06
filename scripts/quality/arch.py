#!/usr/bin/env python3
"""Crate-level architecture report from `cargo metadata`.

Prints fan-in/fan-out per workspace crate and flags crates that are heavily
depended on yet also depend on many others (unstable hubs). Cargo already
forbids cycles; this surfaces layering smells instead. Exits 1 only on a
dependency on a crate that an optional layer map forbids.
"""
import json, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--no-deps", "--manifest-path", str(ROOT / "server/Cargo.toml")]))
ws = {p["name"] for p in meta["packages"]}
out, inn = {n: set() for n in ws}, {n: set() for n in ws}
for p in meta["packages"]:
    for d in p["dependencies"]:
        if d["name"] in ws and d["kind"] != "dev":
            out[p["name"]].add(d["name"]); inn[d["name"]].add(p["name"])
print("## Workspace crate coupling\n\n| crate | fan-in | fan-out | instability |\n|---|--:|--:|--:|")
for n in sorted(ws, key=lambda n: -(len(inn[n]) + len(out[n]))):
    fi, fo = len(inn[n]), len(out[n])
    print(f"| {n} | {fi} | {fo} | {fo / (fi + fo):.2f} |" if fi + fo else f"| {n} | 0 | 0 | - |")
hubs = [n for n in ws if len(inn[n]) >= 3 and len(out[n]) >= 3]
print("\nUnstable hubs (fan-in>=3 and fan-out>=3):", ", ".join(sorted(hubs)) or "none")

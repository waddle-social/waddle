#!/usr/bin/env python3
"""Rank the most complex functions and largest files in Rust and TS sources.

Heuristic, dependency-free: cyclomatic complexity is 1 plus the count of
branching tokens in a function body; length is its line count. Good enough to
rank hotspots, not to certify them.
"""
import json, re, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SKIP = {"node_modules", "target", "vendor", ".git", "dist", ".astro", "generated"}
RUST_FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?fn\s+(\w+)")
TS_FN = re.compile(r"^\s*(?:export\s+)?(?:async\s+)?function\s+(\w+)|^\s*(?:export\s+)?const\s+(\w+)\s*=\s*(?:async\s*)?\([^)]*\)\s*(?::\s*[^=]+)?=>")
BRANCH = re.compile(r"\b(if|else if|for|while|loop|match|case|catch)\b|&&|\|\||\?\?|=>\s*\{?\s*$|\?[^?:]")
EXTS = {".rs": RUST_FN, ".ts": TS_FN, ".tsx": TS_FN, ".mjs": TS_FN, ".vue": TS_FN, ".astro": TS_FN}


def files():
    for p in ROOT.rglob("*"):
        if p.suffix in EXTS and p.is_file() and not (SKIP & set(p.relative_to(ROOT).parts)):
            yield p


def analyse(path):
    lines = path.read_text(errors="replace").splitlines()
    pat = EXTS[path.suffix]
    starts = [(i, next(g for g in m.groups() if g)) for i, l in enumerate(lines) if (m := pat.match(l))]
    out = []
    for n, (i, name) in enumerate(starts):
        end = starts[n + 1][0] if n + 1 < len(starts) else len(lines)
        body = lines[i:end]
        code = [l for l in body if l.strip() and not l.strip().startswith(("//", "///", "*"))]
        cc = 1 + sum(len(BRANCH.findall(l)) for l in code if not l.lstrip().startswith("//"))
        out.append({"file": str(path.relative_to(ROOT)), "line": i + 1, "fn": name, "loc": len(code), "cc": cc})
    return len(lines), out


def main():
    top = int(sys.argv[1]) if len(sys.argv) > 1 else 20
    fns, sizes = [], []
    for p in files():
        n, f = analyse(p)
        sizes.append((n, str(p.relative_to(ROOT)), len(f)))
        fns += f
    fns.sort(key=lambda f: (f["cc"], f["loc"]), reverse=True)
    sizes.sort(reverse=True)
    if "--json" in sys.argv:
        json.dump({"functions": fns[:top], "files": sizes[:top]}, sys.stdout, indent=1)
        return
    print(f"## Most complex functions (top {top}, heuristic cyclomatic)\n")
    print("| cc | loc | function | location |\n|--:|--:|---|---|")
    for f in fns[:top]:
        print(f"| {f['cc']} | {f['loc']} | `{f['fn']}` | {f['file']}:{f['line']} |")
    print(f"\n## Largest files (top {top})\n")
    print("| lines | functions | file |\n|--:|--:|---|")
    for n, name, c in sizes[:top]:
        print(f"| {n} | {c} | {name} |")


main()

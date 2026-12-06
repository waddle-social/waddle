#!/usr/bin/env python3
"""Rank the most complex functions and largest files in Rust and TS sources.

Uses rust-code-analysis-cli (cognitive and cyclomatic complexity per function)
when it is on PATH, as in the Nix dev shell. Otherwise it falls back to a
dependency-free heuristic: 1 plus the count of branching tokens in a function
body. The fallback mis-scopes nested TS functions; treat it as a hotspot ranking.
"""
import shutil
import json, re, subprocess, sys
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


RCA_DIRS = ["server/crates", "server/extensions", "chat/src", "apps", "website", "operator", "colony"]


def rca():
    """Per-function metrics from rust-code-analysis-cli, or None when absent."""
    exe = shutil.which("rust-code-analysis-cli")
    if not exe:
        return None
    cmd = [exe, "-m", "-O", "json"]
    for d in RCA_DIRS:
        if (ROOT / d).exists():
            cmd += ["-p", str(ROOT / d)]
    cmd += ["-I", "*.rs", "*.ts", "*.tsx", "*.mjs", "-X", "**/node_modules/**", "**/target/**", "**/vendor/**", "**/dist/**"]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    fns, sizes = [], []

    def walk(node, rel):
        if node.get("kind") == "function":
            m = node["metrics"]
            fns.append({"file": rel, "line": node["start_line"], "fn": node["name"], "loc": int(m["loc"]["sloc"]),
                        "cc": int(m["cyclomatic"]["sum"]), "cog": int(m["cognitive"]["sum"])})
        for c in node.get("spaces", []):
            walk(c, rel)

    for line in proc.stdout.splitlines():
        try:
            unit = json.loads(line)
        except ValueError:
            continue
        rel = str(Path(unit["name"]).resolve().relative_to(ROOT)) if Path(unit["name"]).is_absolute() else unit["name"]
        before = len(fns)
        walk(unit, rel)
        sizes.append((unit["end_line"], rel, len(fns) - before))
    return fns, sizes


def main():
    top = int(sys.argv[1]) if len(sys.argv) > 1 else 20
    got = rca()
    engine = "rust-code-analysis" if got else "heuristic"
    if got:
        fns, sizes = got
    else:
        fns, sizes = [], []
        for p in files():
            n, f = analyse(p)
            sizes.append((n, str(p.relative_to(ROOT)), len(f)))
            fns += f
    fns.sort(key=lambda f: (f.get("cog", 0), f["cc"], f["loc"]), reverse=True)
    sizes.sort(reverse=True)
    if "--json" in sys.argv:
        json.dump({"functions": fns[:top], "files": sizes[:top]}, sys.stdout, indent=1)
        return
    print(f"## Most complex functions (top {top}, engine: {engine})\n")
    print("| cognitive | cyclomatic | loc | function | location |\n|--:|--:|--:|---|---|")
    for f in fns[:top]:
        print(f"| {f.get('cog', '-')} | {f['cc']} | {f['loc']} | `{f['fn']}` | {f['file']}:{f['line']} |")
    print(f"\n## Largest files (top {top})\n")
    print("| lines | functions | file |\n|--:|--:|---|")
    for n, name, c in sizes[:top]:
        print(f"| {n} | {c} | {name} |")


main()

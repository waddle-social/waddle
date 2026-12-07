#!/usr/bin/env python3
"""Refuse to publish a GitOps bundle whose substitutions are not published yet.

The waddle-next bundle is applied by Flux with postBuild.substituteFrom the
waddle-next-server-image ConfigMap. That ConfigMap is published by the server
pipeline (publishWaddleNextServerImage), independently of this bundle. A
bundle that references a ${WADDLE_NEXT_*} variable the published ConfigMap
does not carry yet substitutes to an empty string and Flux's dry-run rejects
the whole kustomization. This check fails before the push instead.

A variable is a problem when the published ConfigMap lacks it, holds an empty
value, or holds an all-zero placeholder (sha256:000... or 40 zeros). A
variable written with a default (${VAR:-default}) is exempt. Variables that
are not WADDLE_NEXT_* are ignored.

Usage:
  check_published_substitutions.py GITOPS_DIR PUBLISHED_CONFIGMAP_YAML

PUBLISHED_CONFIGMAP_YAML is a file, or a directory (the extracted artifact)
that holds the ConfigMap. Only the standard library is used.
"""

from pathlib import Path
import re
import sys

PREFIX = "WADDLE_NEXT_"
CONFIGMAP_NAME = "waddle-next-server-image"
# "$${VAR}" is Flux's escape for a literal, so it is not a reference.
_REFERENCE = re.compile(r"(?<!\$)\$\{(WADDLE_NEXT_[A-Za-z0-9_]*)([^}]*)\}")
_PLACEHOLDER = re.compile(r"(?:sha256:)?0+\Z")


def referenced_variables(gitops_dir):
    """Map each required variable (no default) to the files referencing it."""
    required = {}
    for path in sorted(Path(gitops_dir).rglob("*")):
        if not path.is_file() or path.suffix not in (".yaml", ".yml"):
            continue
        for line in path.read_text().splitlines():
            if line.lstrip().startswith("#"):
                continue
            for name, modifier in _REFERENCE.findall(line):
                if modifier.startswith(":-") or modifier.startswith("-"):
                    continue
                required.setdefault(name, set()).add(str(path))
    return required


def _unquote(value):
    value = value.strip()
    if value[:1] in ("'", '"'):
        quote = value[0]
        end = value.find(quote, 1)
        return value[1:end] if end != -1 else value[1:]
    return re.split(r"\s+#", value, maxsplit=1)[0].strip()


def parse_configmap_data(text):
    """Return the scalar entries of `data:` in the named ConfigMap document."""
    for document in re.split(r"(?m)^---\s*$", text):
        if not re.search(rf"(?m)^\s+name:\s*{CONFIGMAP_NAME}\s*$", document):
            continue
        data = {}
        in_data = False
        for line in document.splitlines():
            if re.match(r"data:\s*$", line):
                in_data = True
                continue
            if not in_data:
                continue
            if line.strip() == "" or line.lstrip().startswith("#"):
                continue
            match = re.match(r"\s+([A-Za-z0-9_.-]+):(?:\s+(.*))?$", line)
            if not match:
                break  # next top-level key ends the data block
            data[match.group(1)] = _unquote(match.group(2) or "")
        return data
    raise ValueError(f"no ConfigMap named {CONFIGMAP_NAME} found")


def is_placeholder(value):
    return bool(_PLACEHOLDER.match(value))


def find_problems(required, data):
    problems = []
    for name in sorted(required):
        if name not in data:
            problems.append((name, "is missing from the published ConfigMap"))
        elif data[name] == "":
            problems.append((name, "is empty in the published ConfigMap"))
        elif is_placeholder(data[name]):
            problems.append((name, f"is an all-zero placeholder ({data[name]})"))
    return problems


def load_published(path):
    path = Path(path)
    if path.is_dir():
        candidates = sorted(p for p in path.rglob("*") if p.suffix in (".yaml", ".yml"))
        texts = [p.read_text() for p in candidates]
    else:
        # Sonar false positive (path traversal): the CI gitopsPush task passes
        # the directory flux just pulled, and the file is only read.
        texts = [path.read_text()]  # NOSONAR
    for text in texts:
        try:
            return parse_configmap_data(text)
        except ValueError:
            continue
    raise ValueError(f"no ConfigMap named {CONFIGMAP_NAME} found in {path}")


def main(argv):
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    gitops_dir, published = argv[1], argv[2]
    try:
        data = load_published(published)
    except (OSError, ValueError) as error:
        print(f"check_published_substitutions: cannot read published ConfigMap: {error}", file=sys.stderr)
        return 1
    required = referenced_variables(gitops_dir)
    problems = find_problems(required, data)
    if not problems:
        print(f"check_published_substitutions: all {len(required)} {PREFIX}* variables are published.")
        return 0
    print("check_published_substitutions: refusing to publish the GitOps bundle.", file=sys.stderr)
    for name, reason in problems:
        files = ", ".join(sorted(required[name]))
        print(f"  {name} {reason} (referenced by {files})", file=sys.stderr)
    print(
        "The server pipeline has not published these values yet. Wait for "
        "waddle-server-default (task publishWaddleNextServerImage) to succeed "
        "on main, then re-run this failed cloud job.",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))

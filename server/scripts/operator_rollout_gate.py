#!/usr/bin/env python3
"""Wait until the published operator covers every operator change in HEAD.

The waddle-next server image must not roll ahead of the operator that
renders its Deployment: a server change can depend on a field the operator
learnt to project in the same commit. The operator pipeline publishes its
GitOps artifact with the commit it was built from as the revision
annotation. This gate passes once that commit descends from the last commit
in HEAD that touched an operator path, and the artifact has been published
for at least the settle time, long enough for Flux to fetch and roll it
before the server artifact lands.

Usage:
  operator_rollout_gate.py --artifact REF [--settle-seconds N]
      [--timeout-seconds N] [--poll-seconds N] -- PATH...
"""

import argparse
from datetime import datetime, timezone
import json
import re
import subprocess
import sys
import time

REVISION = "org.opencontainers.image.revision"
CREATED = "org.opencontainers.image.created"
_REVISION = re.compile(r"@sha1:([0-9a-f]{40})\Z")
_ARTIFACT = re.compile(r"[A-Za-z0-9][A-Za-z0-9._/:@+-]*")


def parse_revision(value):
    """The commit of a Flux `<ref>@sha1:<sha>` revision."""
    match = _REVISION.search(value or "")
    if not match:
        raise ValueError(f"revision {value!r} is not <ref>@sha1:<40 hex>")
    return match.group(1)


def parse_created(value):
    """An RFC 3339 timestamp as an aware datetime."""
    parsed = datetime.fromisoformat((value or "").replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError(f"created {value!r} has no time zone")
    return parsed


def evaluate(annotations, required, now, settle_seconds, is_ancestor):
    """(ready, reason) for one observation of the operator artifact."""
    if annotations is None:
        return False, "the operator artifact is not published yet"
    try:
        published = parse_revision(annotations.get(REVISION))
        created = parse_created(annotations.get(CREATED))
    except ValueError as error:
        return False, f"the operator artifact is not usable: {error}"
    if required and not is_ancestor(required, published):
        return False, f"the operator artifact is at {published}, which does not contain {required}"
    age = (now - created).total_seconds()
    if age < settle_seconds:
        return False, f"the operator artifact at {published} was published {int(age)}s ago"
    return True, f"the operator artifact at {published} contains {required or 'every operator change'}"


def git(*arguments, check=True):
    return subprocess.run(["git", *arguments], check=check, capture_output=True, text=True)


def last_change(paths):
    """The newest commit in HEAD that touched any of the repository-relative `paths`."""
    pathspecs = [f":(top){path}" for path in paths]
    sha = git("log", "-1", "--format=%H", "HEAD", "--", *pathspecs).stdout.strip()
    return sha or None


def is_ancestor(required, published):
    if git("cat-file", "-e", f"{published}^{{commit}}", check=False).returncode != 0:
        git("fetch", "--quiet", "origin", "main", check=False)
    return git("merge-base", "--is-ancestor", required, published, check=False).returncode == 0


def artifact_reference(value):
    """An artifact reference that oras cannot read as one of its options."""
    if not _ARTIFACT.fullmatch(value or ""):
        raise argparse.ArgumentTypeError(f"{value!r} is not an artifact reference")
    return value


def annotations(reference):
    if not _ARTIFACT.fullmatch(reference):
        raise ValueError(f"{reference!r} is not an artifact reference")
    result = subprocess.run(
        ["oras", "manifest", "fetch", "--", reference], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        print(result.stderr.strip(), file=sys.stderr)
        return None
    return json.loads(result.stdout).get("annotations") or {}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--artifact", required=True, type=artifact_reference)
    parser.add_argument("--settle-seconds", type=int, default=600)
    parser.add_argument("--timeout-seconds", type=int, default=5400)
    parser.add_argument("--poll-seconds", type=int, default=30)
    parser.add_argument("paths", nargs="+")
    options = parser.parse_args(argv)

    if git("rev-parse", "--is-shallow-repository").stdout.strip() == "true":
        git("fetch", "--quiet", "--unshallow", "origin")
    required = last_change(options.paths)
    print(f"operator change to wait for: {required or 'none'}")
    deadline = time.monotonic() + options.timeout_seconds
    while True:
        ready, reason = evaluate(
            annotations(options.artifact),
            required,
            datetime.now(timezone.utc),
            options.settle_seconds,
            is_ancestor,
        )
        print(reason, flush=True)
        if ready:
            return 0
        if time.monotonic() >= deadline:
            print(
                f"giving up after {options.timeout_seconds}s: the server image must not reach "
                "waddle-next before the operator built from the same changes",
                file=sys.stderr,
            )
            return 1
        time.sleep(options.poll_seconds)


if __name__ == "__main__":
    sys.exit(main())

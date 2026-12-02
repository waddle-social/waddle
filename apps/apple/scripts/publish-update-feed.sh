#!/usr/bin/env bash
# Record a signed Mac build in the update feed on the `appcast` branch, which
# https://waddle.social/appcast/macos.xml serves to installed apps.
#
# Usage:
#   ./apps/apple/scripts/publish-update-feed.sh unstable|promote <.update.json> <disk image URL> <notes>
#
# Environment:
#   DRY_RUN  1 applies the change to a copy of the feed and pushes nothing,
#            to learn whether a promotion would be accepted
#
# Needs bun, and push access to origin.

set -euo pipefail

[[ $# -eq 4 ]] || { echo "usage: $0 unstable|promote <.update.json> <url> <notes>" >&2; exit 64; }
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
BRANCH=appcast
FEED="$(mktemp -d)/feed"
trap 'git -C "$REPO_ROOT" worktree remove --force "$FEED" 2>/dev/null || true' EXIT

checkout_feed() {
  git -C "$REPO_ROOT" worktree remove --force "$FEED" 2>/dev/null || true
  if git -C "$REPO_ROOT" fetch --quiet origin "$BRANCH" 2>/dev/null; then
    git -C "$REPO_ROOT" worktree add --quiet --detach "$FEED" FETCH_HEAD
  else
    # First publication: the branch holds the feed and nothing else.
    git -C "$REPO_ROOT" worktree add --quiet --detach "$FEED"
    git -C "$FEED" checkout --quiet --orphan "$BRANCH"
    git -C "$FEED" rm -rf --quiet .
  fi
}

# Two workflows write the feed; whoever loses the push applies its change again
# on top of the winner's.
for attempt in 1 2 3 4 5; do
  checkout_feed
  bun "$REPO_ROOT/apps/apple/scripts/update-feed.ts" "$1" --feed "$FEED" --build "$2" --url "$3" --notes "$4"
  [[ "${DRY_RUN:-0}" != 1 ]] || exit 0
  git -C "$FEED" add macos.json macos.xml
  if git -C "$FEED" diff --cached --quiet; then
    echo "==> Feed unchanged" >&2
    exit 0
  fi
  git -C "$FEED" -c user.name="github-actions[bot]" -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
    commit --quiet -m "chore(apple): $1 $3"
  if git -C "$FEED" push --quiet origin "HEAD:refs/heads/$BRANCH"; then
    echo "==> Feed updated ($1)" >&2
    exit 0
  fi
  echo "==> Push lost a race (attempt $attempt); retrying" >&2
  sleep $((attempt * 2))
done
echo "could not push the update feed" >&2
exit 1

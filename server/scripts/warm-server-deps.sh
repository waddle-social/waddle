#!/usr/bin/env bash
# Ensure `checks.x86_64-linux.waddle-server-check-deps` is present in Cachix
# before parallel consumers build member layers on top of it. On warm runs,
# probing the `.narinfo` avoids downloading the ~1.3 GiB dependency tarball.
set -euo pipefail

attr="${WADDLE_CHECK_DEPS_ATTR:-../#checks.x86_64-linux.waddle-server-check-deps}"
cache_url="${WADDLE_CACHIX_URL:-https://waddle-social.cachix.org}"

out_path="$(nix eval --raw "${attr}.outPath")"
if [[ "${out_path}" != /nix/store/* ]]; then
  echo "unexpected store path from nix eval: ${out_path}" >&2
  exit 1
fi
store_hash="${out_path#/nix/store/}"
store_hash="${store_hash%%-*}"
if [[ ! "${store_hash}" =~ ^[0-9a-z]{32}$ ]]; then
  echo "unexpected store hash from nix eval: ${out_path}" >&2
  exit 1
fi

if curl -fsSI --retry 3 --retry-delay 2 "${cache_url}/${store_hash}.narinfo" >/dev/null; then
  echo "waddle-server-check-deps already cached in Cachix: ${out_path}"
  exit 0
fi

echo "waddle-server-check-deps cache miss; building ${out_path}"
exec nix build --print-build-logs --print-out-paths \
  --option sandbox true --option sandbox-fallback false \
  "${attr}"

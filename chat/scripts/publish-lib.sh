#!/usr/bin/env bash
# Publish the embeddable chat package (dist-pkg/, see scripts/package-lib.mjs)
# as an OCI artifact, so embedding sites such as rawkode.chat can pull the
# exact build without building Waddle (no Rust, WASM or Nix needed on their
# side) until it is published to a package registry.
#
# The artifact holds one chat-lib.tar.gz layer whose root is the package:
# package.json, index.js, style.css, chunks, _waddle/, static/, sw.js and the
# Astro integration in astro/. A consumer extracts it to a directory and
# imports `astro/index.mjs` from there.
set -euo pipefail

repository="ghcr.io/waddle-social/waddle/chat-lib"
GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"

[[ -s dist-pkg/package.json ]] || { echo "missing dist-pkg/package.json" >&2; exit 1; }
[[ -s dist-pkg/index.js ]] || { echo "missing dist-pkg/index.js" >&2; exit 1; }
[[ -s dist-pkg/sw.js ]] || { echo "missing dist-pkg/sw.js" >&2; exit 1; }
[[ -s dist-pkg/astro/index.mjs ]] || { echo "missing dist-pkg/astro/index.mjs" >&2; exit 1; }
if find dist-pkg -name '*.map' -print -quit | grep -q .; then
	echo "Refusing to publish dist-pkg with source maps" >&2
	exit 1
fi

full_sha="$(git rev-parse HEAD)"
short_sha="$(git rev-parse --short HEAD)"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
tar -C dist-pkg -czf "${work}/chat-lib.tar.gz" .

echo "${GITHUB_TOKEN}" | oras login ghcr.io -u "${GITHUB_ACTOR}" --password-stdin
# oras only pushes files by relative path.
cd "${work}"
oras push \
	--artifact-type "application/vnd.waddle.chat-lib.v1" \
	--annotation "org.opencontainers.image.source=https://github.com/waddle-social/waddle" \
	--annotation "org.opencontainers.image.revision=${full_sha}" \
	--annotation "org.opencontainers.image.description=Embeddable Waddle chat package (chat/dist-pkg)" \
	--annotation "org.opencontainers.image.licenses=AGPL-3.0-or-later" \
	"${repository}:sha-${short_sha},main" \
	"chat-lib.tar.gz:application/vnd.oci.image.layer.v1.tar+gzip"
echo "published ${repository}:sha-${short_sha} ($(oras resolve "${repository}:sha-${short_sha}"))"

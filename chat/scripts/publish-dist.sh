#!/usr/bin/env bash
# Publish the production web client build as an OCI artifact, so other
# deployments of the client (rawkode.chat) can deploy the exact build that
# waddle.chat runs without building Waddle themselves.
#
# Runs from chat/ after deploy, so dist/ is the stripped production build that
# waddle.chat runs. The artifact holds one chat-dist.tar.gz layer with:
#   dist/                          the Astro build (client assets + worker)
#   .wrangler/deploy/config.json   redirects wrangler to dist/server/wrangler.json
#   artifact.json                  source revision and the wrangler version
#
# A consumer extracts the tarball, rewrites dist/server/wrangler.json with its
# own deployment identity (name, routes, vars) and runs `wrangler deploy` in
# the extracted directory.
set -euo pipefail

repository="ghcr.io/waddle-social/waddle/chat-dist"
GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"

test -s dist/server/wrangler.json
test -s .wrangler/deploy/config.json
if find dist/client -name '*.map' -print -quit | grep -q .; then
	echo "Refusing to publish dist/client with source maps; run sourcemaps:strip first" >&2
	exit 1
fi

full_sha="$(git rev-parse HEAD)"
short_sha="$(git rev-parse --short HEAD)"
wrangler_version="$(bun --print 'require("wrangler/package.json").version')"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
mkdir -p "${work}/root/.wrangler/deploy"
cp -R dist "${work}/root/dist"
cp .wrangler/deploy/config.json "${work}/root/.wrangler/deploy/config.json"
cat > "${work}/root/artifact.json" <<EOF
{
	"source": "https://github.com/waddle-social/waddle",
	"revision": "${full_sha}",
	"wrangler": "${wrangler_version}"
}
EOF
tar -C "${work}/root" -czf "${work}/chat-dist.tar.gz" dist .wrangler artifact.json

echo "${GITHUB_TOKEN}" | oras login ghcr.io -u "${GITHUB_ACTOR}" --password-stdin
# oras only pushes files by relative path.
cd "${work}"
oras push \
	--artifact-type "application/vnd.waddle.chat-dist.v1" \
	--annotation "org.opencontainers.image.source=https://github.com/waddle-social/waddle" \
	--annotation "org.opencontainers.image.revision=${full_sha}" \
	--annotation "org.opencontainers.image.description=Waddle web client production build (chat/dist)" \
	--annotation "org.opencontainers.image.licenses=AGPL-3.0-or-later" \
	"${repository}:sha-${short_sha},main" \
	"chat-dist.tar.gz:application/vnd.oci.image.layer.v1.tar+gzip"
echo "published ${repository}:sha-${short_sha} ($(oras resolve "${repository}:sha-${short_sha}"))"

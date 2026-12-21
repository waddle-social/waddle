package cuenv

import (
	"github.com/cuenv/cuenv/schema"
	c "github.com/cuenv/cuenv/contrib/contributors"
	wc "github.com/waddle-social/waddle/ci/contributors"
)

// Execution roots hold declared inputs only, and bun's symlinked node_modules
// is not one of them, so each task installs its workspace's dependencies in
// its own root. Scripts stay off: they need the other workspaces' build output.
let _bunManifests = schema.#ModuleFiles & {paths: [
	"package.json",
	"bun.lock",
	"chat/package.json",
	"colony/package.json",
	"design/package.json",
	// chat, colony and website link @waddle/design from the workspace.
	"design/src/**",
	"design/assets/**",
	"website/package.json",
	"server/wasm-pkg/waddle-xmpp-client-wasm/package.json",
]}

schema.#Project & {
	name: "waddle-design"

	runtime: {
		type:  "nix"
		flake: ".."
	}

	cache: remote: wc.#NamespaceRemoteCache

	ci: providers: ["github"]
	ci: contributors: [
		wc.#Nix,
		wc.#Hestia,
		wc.#NamespaceBazelCache,
		wc.#CuenvRelease,
		c.#BunWorkspace,
	]

	ci: provider: github: {
		runner: "namespace-profile-linux-x86"
		runners: arch: {
			"linux-x64":    "namespace-profile-linux-x86"
			"darwin-arm64": "namespace-profile-darwin-arm64"
			amd64:          "namespace-profile-linux-x86"
		}
	}

	ci: pipelines: {
		pullRequest: {
			when: manual: true
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				contents:   "read"
				"id-token": "write"
				packages:   "none"
			}
			"tasks": [tasks.test]
		}
	}

	tasks: {
		// Runs Panda codegen + cssgen on a fixture that uses the preset.
		test: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter @waddle/design && bun test"]
			inputs: [
				_bunManifests,
				"package.json",
				"src/**",
				"test/**",
			]
		}
	}
}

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
	name: "waddle-colony"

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
		wc.#Infisical,
		wc.#InfisicalOidc,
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
		default: {
			// A push to main publishes or deploys: let a running one finish.
			concurrency: cancelInProgress: false
			environment: "production"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: permissions: {"id-token": "write", packages: "none"}
			"tasks": [tasks.deployMain]
		}
		pullRequest: {
			when: manual: true
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				contents:   "read"
				"id-token": "write"
				packages:   "none"
			}
			"tasks": [tasks.oidcSmoke]
		}
	}

	tasks: {
		build: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter @waddle/colony --filter @waddle/design && bun run build"]
			inputs: [
				_bunManifests,
				"package.json",
				"astro.config.ts",
				"panda.config.ts",
				"tsconfig.json",
				"worker-configuration.d.ts",
				"wrangler.jsonc",
				"drizzle.config.ts",
				"src/**",
				"public/**",
				"drizzle/**",
				schema.#ModuleFiles & {paths: ["design/package.json", "design/src/**", "design/assets/**"]},
			]
			outputs: [
				"dist/**",
			]
		}
		oidcSmoke: schema.#Task & {
			// Run the installed workspace CLI and local workerd on every pipeline.
			// D1 and Secrets Store fixtures remain isolated in a temporary directory.
			hermetic: false
			command:  "bun"
			args: ["run", "scripts/smoke-oidc.mjs"]
			dependsOn: [tasks.build]
			inputs: [
				schema.#ModuleFiles & {paths: ["package.json", "bun.lock"]},
				"package.json",
				"scripts/smoke-oidc.mjs",
				"scripts/oidc-smoke-worker.mjs",
				"drizzle/**",
				"dist/**",
			]
		}
		dev: schema.#Task & {
			command: "bun"
			args: ["run", "dev"]
		}
		migrateProduction: schema.#Task & {
			command: "bun"
			args: ["x", "wrangler", "d1", "migrations", "apply", "colony", "--remote"]
			dependsOn: [tasks.oidcSmoke]
			inputs: [
				"wrangler.jsonc",
				"drizzle/**",
			]
			outputs: [
				".wrangler/**",
			]
		}
		deployPreview: schema.#Task & {
			command: "bun"
			args: ["x", "wrangler", "versions", "upload"]
			dependsOn: [tasks.oidcSmoke]
			captures: previewUrl: {
				pattern: "Version Preview URL: (.+)"
			}
			outputs: [
				".wrangler/**",
			]
		}
		deployProduction: schema.#Task & {
			command: "bun"
			args: ["x", "wrangler", "deploy"]
			dependsOn: [tasks.migrateProduction]
			inputs: [
				"wrangler.jsonc",
				"dist/**",
				"drizzle/**",
			]
			outputs: [
				".wrangler/**",
			]
		}
		deployMain: schema.#Task & {
			command: "true"
			dependsOn: [tasks.deployProduction]
		}
	}
}

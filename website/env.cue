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
	name: "waddle-website"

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
			"tasks": [tasks.build]
		}
	}

	tasks: {
		generateTypes: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run generate-types"]
			inputs: [
				_bunManifests,
				"package.json",
				"wrangler.jsonc",
			]
			outputs: [
				"worker-configuration.d.ts",
			]
		}
		dbGenerate: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run db:generate"]
			inputs: [
				_bunManifests,
				"package.json",
				"drizzle.config.ts",
				"src/db/schema.ts",
				// The generated tree is also an input: a hermetic task owns what
				// it declares as output and removes tracked files in it that it
				// did not write, so drizzle-kit would delete earlier migrations
				// and meta files it only reads.
				"drizzle/**",
			]
			outputs: [
				"drizzle/**",
			]
		}
		build: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run build"]
			dependsOn: [tasks.generateTypes]
			inputs: [
				_bunManifests,
				"package.json",
				"astro.config.ts",
				"panda.config.ts",
				"tsconfig.json",
				"worker-configuration.d.ts",
				"wrangler.jsonc",
				"src/**",
				"public/**",
				schema.#ModuleFiles & {paths: ["design/package.json", "design/src/**", "design/assets/**"]},
			]
			outputs: [
				"dist/**",
			]
		}
		dev: schema.#Task & {
			command: "bun"
			args: ["run", "dev"]
		}
		migrateLocal: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run db:migrate:local"]
			dependsOn: [tasks.dbGenerate]
			inputs: [
				_bunManifests,
				"package.json",
				"wrangler.jsonc",
				"drizzle/**",
			]
			outputs: [
				".wrangler/**",
			]
		}
		migrateProduction: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run db:migrate:remote"]
			dependsOn: [tasks.build, tasks.dbGenerate]
			inputs: [
				_bunManifests,
				"package.json",
				"wrangler.jsonc",
				"drizzle/**",
			]
			outputs: [
				".wrangler/**",
			]
		}
		deployPreview: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun x wrangler versions upload"]
			dependsOn: [tasks.build]
			inputs: [
				_bunManifests,
				"package.json",
				"wrangler.jsonc",
				"dist/**",
			]
			captures: previewUrl: {
				pattern: "Version Preview URL: (.+)"
			}
			outputs: [
				".wrangler/**",
			]
		}
		deployProduction: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter website --filter @waddle/design && bun run deploy"]
			dependsOn: [tasks.migrateProduction]
			inputs: [
				_bunManifests,
				"package.json",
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

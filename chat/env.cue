package cuenv

import (
	"github.com/cuenv/cuenv/schema"
	c "github.com/cuenv/cuenv/contrib/contributors"
	wc "github.com/waddle-social/waddle/ci/contributors"
	"list"
)

// These source inputs can change the generated wasm-bindgen glue or WebAssembly
// binary. The three crate paths are the complete local dependency graph of the
// browser binding crate.
let _WasmSourceInputs = [
	schema.#ModuleFiles & {paths: [
		"flake.lock",
		"flake.nix",
		"server/Cargo.lock",
		"server/Cargo.toml",
		"server/vendor/**",
		"server/crates/waddle-xmpp-client-wasm/**",
		"server/crates/waddle-xmpp-client/**",
		"server/crates/waddle-xmpp-core/**",
		"server/rust-toolchain.toml",
	]},
]

// The local UI builder also depends on its invocation and package contract.
// The task-level sentinel below handles cuenv's cross-project affected match.
let _WasmBuildInputs = list.Concat([_WasmSourceInputs, [
	"env.cue",
	"package.json",
	"scripts/build-xmpp-wasm.mjs",
]])

let _NativeTelemetryContractInputs = [
	"env.cue",
	"package.json",
	"tests/native-telemetry-off.test.ts",
	schema.#ModuleFiles & {paths: [
		"flake.nix",
		"apps/android/build.gradle.kts",
		"apps/android/app/build.gradle.kts",
		"apps/android/core/client/build.gradle.kts",
		"apps/android/gradle/libs.versions.toml",
		"apps/android/settings.gradle.kts",
		"apps/android/gradle.properties",
		"apps/android/app/src/**",
		"apps/apple/project.yml",
		"apps/apple/Waddle.xcodeproj/project.pbxproj",
		"apps/apple/Waddle/**",
		"apps/apple/WaddleKit/**",
		"scripts/check-native-remote-telemetry.sh",
		"scripts/native-telemetry-cargo-closure.py",
		// The wasm and FFI crates and their path-dependency closure; guarded by
		// server/scripts/test_ci_trigger_inputs.py.
		"server/crates/waddle-xmpp-client-ffi/**",
		"server/crates/waddle-xmpp-client-wasm/**",
		"server/crates/waddle-xmpp-client/**",
		"server/crates/waddle-xmpp-core/**",
		"server/vendor/**",
		"server/wasm-pkg/waddle-xmpp-client-wasm/**",
	]},
]

// Execution roots hold declared inputs only, and bun's symlinked node_modules
// is not one of them, so each task installs its workspace's dependencies in
// its own root. Scripts stay off: they need the other workspaces' build output.
// Ignored by git, so a glob does not select them: named explicitly.
let _wasmPkgBuild = schema.#ModuleFiles & {paths: [
	"server/wasm-pkg/waddle-xmpp-client-wasm/waddle_xmpp_client_wasm_bg.js",
	"server/wasm-pkg/waddle-xmpp-client-wasm/waddle_xmpp_client_wasm_bg.wasm",
	"server/wasm-pkg/waddle-xmpp-client-wasm/waddle_xmpp_client_wasm_bg.wasm.d.ts",
]}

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
	name: "waddle-chat"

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
			provider: github: permissions: {
				"id-token":      "write"
				packages:        "write"
				"pull-requests": "none"
			}
			"tasks": [tasks.nativeTelemetryContract, tasks.deploy, tasks.publishDist, tasks.publishLib]
		}
		queueChecks: {
			when: manual: true
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {contents: "read", "id-token": "write", packages: "none"}
			"tasks": [tasks.wasmBuildContract, tasks.tokensCheck, tasks.tokensTest, tasks.nativeTelemetryContract, tasks.test, tasks.lint, tasks.build, tasks.libSmoke, tasks.pkgSmoke]
		}
	}

	tasks: {
		wasmBuildContract: schema.#Task & {
			command: "bun"
			args: ["test", "tests/wasm-ui-build-contract.test.ts"]
			inputs: list.Concat([_WasmBuildInputs, ["tests/wasm-ui-build-contract.test.ts"]])
		}

		// A task without path inputs is always affected; its dependency edge
		// keeps a triggered WASM workflow from being skipped.
		wasmPipelineTrigger: schema.#Task & {
			command: "true"
		}

		// Builds WASM from Rust source for lint and build tasks.
		// The script always rebuilds so CI never needs committed artifacts.
		// cargo loads every member manifest of the server workspace, which the narrow
		// WASM inputs deliberately do not copy, so it runs in the checkout.
		buildWasm: schema.#Task & {
			hermetic: false
			command:  "bun"
			args: ["run", "wasm:build"]
			dependsOn: [wasmPipelineTrigger]
			inputs: _WasmBuildInputs
			outputs: [
				"../server/wasm-pkg/waddle-xmpp-client-wasm/**",
			]
		}

		generateTypes: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun run generate-types"]
			inputs: [
				_bunManifests,
				"package.json",
				"wrangler.jsonc",
			]
			outputs: [
				"worker-configuration.d.ts",
			]
		}

		// Generates styled-system/ (Panda CSS tokens, recipes and types) from
		// panda.config.ts. tsconfig.json includes its .d.ts files and
		// astro.config.mjs aliases it, so typecheck, build and Knip need it.
		pandaCodegen: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun run panda:codegen"]
			inputs: [
				_bunManifests,
				"package.json",
				"panda.config.ts",
			]
			outputs: [
				"styled-system/**",
			]
		}

		nativeTelemetryContract: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun test tests/native-telemetry-off.test.ts"]
			dependsOn: [buildWasm, generateTypes]
			inputs: list.Concat([_NativeTelemetryContractInputs, [_bunManifests]])
		}

		// knip resolves the generated styled-system/ and the packaged dist-pkg/ that
		// the fixture host imports, which no dependency of this task produces, so it
		// runs in the checkout.
		lint: schema.#Task & {
			hermetic: false
			command:  "bun"
			args: ["run", "knip"]
			dependsOn: [buildWasm, generateTypes, pandaCodegen]
			inputs: [
				schema.#ModuleFiles & {paths: ["package.json", "bun.lock"]},
				"package.json",
				"knip.json",
				"tsconfig.json",
				"astro.config.mjs",
				"panda.config.ts",
				"src/**",
				"scripts/**",
				"tests/**",
			]
		}

		// Fails when generated native token outputs drift from their sources:
		// the Polar Huddle preset and the frozen sheet in scripts/design-tokens.
		tokensCheck: schema.#Task & {
			command: "bun"
			args: ["../scripts/generate-design-tokens.mjs", "--check"]
			cache: mode: "read-write"
			hermetic: sandbox: "auto"
			inputs: [
				schema.#ModuleFiles & {paths: [
					"scripts/generate-design-tokens.mjs",
					"scripts/design-tokens/**",
					"design/src/preset.ts",
					"apps/apple/Waddle/Assets.xcassets/AccentColor.colorset/Contents.json",
					"apps/apple/Waddle/Design/WaddleTokens.swift",
					"apps/android/app/src/main/kotlin/social/waddle/android/theme/WaddleTokens.kt",
				]},
			]
		}

		// Unit tests for the generator's Panda token resolver.
		tokensTest: schema.#Task & {
			command: "bun"
			args: ["test", "../scripts/design-tokens"]
			cache: mode: "read-write"
			hermetic: sandbox: "auto"
			inputs: [
				schema.#ModuleFiles & {paths: ["scripts/design-tokens/**"]},
			]
		}

		// The suite reads generated outputs, tenant manifests, native sources and
		// scripts across the repository, so it runs in the checkout.
		test: schema.#Task & {
			hermetic: false
			command:  "bun"
			args: ["test"]
			dependsOn: [build]
			inputs: [
				schema.#ModuleFiles & {paths: ["package.json", "bun.lock"]},
				"package.json",
				"tsconfig.json",
				schema.#ModuleFiles & {paths: [
					"scripts/check-native-remote-telemetry.sh",
					"server/crates/waddle-xmpp-client-wasm/Cargo.toml",
					"server/crates/waddle-xmpp-client-wasm/src/**",
					// tests/giphy-allowed-origins.test.ts reads the tenant manifests.
					"infrastructure/waddle.cloud/gitops/waddle-next/*.yaml",
				]},
				"src/**",
				"tests/**",
				"dist/**",
			]
		}

		dev: schema.#Task & {
			command: "bun"
			args: ["x", "wrangler", "dev", "--local", "--port", "4321"]
			dependsOn: [build]
		}

		build: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun run generate-service-worker && bun run copy-background-assets && ./node_modules/.bin/astro check && ./node_modules/.bin/astro build"]
			dependsOn: [buildWasm, generateTypes, pandaCodegen]
			inputs: [
				_wasmPkgBuild,
				buildWasm.outputFiles,
				generateTypes.outputFiles,
				pandaCodegen.outputFiles,
				"scripts/copy-background-assets.mjs",
				_bunManifests,
				schema.#ModuleFiles & {paths: ["env.cue"]},
				"package.json",
				"astro.config.mjs",
				"panda.config.ts",
				"scripts/generate-service-worker.mjs",
				"scripts/resolve-commit-sha.mjs",
				"tsconfig.json",
				"wrangler.jsonc",
				"src/**",
				"public/**",
			]
			outputs: [
				"dist/**",
			]
		}

		// Library build of the chat (`mount()` for embedding hosts such as
		// rawkode.chat), see vite.lib.config.mjs.
		buildLib: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun run copy-background-assets && ./node_modules/.bin/vite build -c vite.lib.config.mjs"]
			dependsOn: [buildWasm, pandaCodegen]
			inputs: [
				_wasmPkgBuild,
				buildWasm.outputFiles,
				pandaCodegen.outputFiles,
				"scripts/copy-background-assets.mjs",
				_bunManifests,
				schema.#ModuleFiles & {paths: ["env.cue"]},
				"package.json",
				"panda.config.ts",
				"scripts/resolve-commit-sha.mjs",
				"tsconfig.json",
				"vite.lib.config.mjs",
				"scripts/vite-plugin-emit-assets.mjs",
				"src/**",
				"public/**",
			]
			outputs: [
				"dist-lib/**",
			]
		}

		// Loads the library build in headless Chromium under the embed CSP, calls
		// mount() and instantiates the real WASM client.
		libSmoke: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && CHROMIUM_PATH=\"$(command -v chromium)\" bun scripts/lib-smoke.mjs"]
			dependsOn: [buildLib]
			inputs: [
				_bunManifests,
				"package.json",
				"scripts/lib-smoke.mjs",
				buildLib.outputFiles,
			]
		}

		// The publishable package: the library build, the Astro integration,
		// typings and the service worker (scripts/package-lib.mjs).
		buildPkg: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && bun run generate-service-worker && bun scripts/package-lib.mjs"]
			dependsOn: [buildLib]
			inputs: [
				_bunManifests,
				"package.json",
				"scripts/generate-service-worker.mjs",
				"scripts/resolve-commit-sha.mjs",
				"scripts/package-lib.mjs",
				"src/service-worker/**",
				"integration/**",
				"package/**",
				buildLib.outputFiles,
			]
			outputs: [
				"dist-pkg/**",
			]
		}

		// Builds a minimal Astro host that uses the packaged integration and
		// loads it in headless Chromium (scripts/pkg-smoke.mjs).
		pkgSmoke: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bun install --frozen-lockfile --ignore-scripts --filter chat --filter @waddle/design && CHROMIUM_PATH=\"$(command -v chromium)\" bun run smoke:pkg"]
			dependsOn: [buildPkg]
			inputs: [
				_bunManifests,
				"package.json",
				"scripts/pkg-smoke.mjs",
				"fixtures/astro-host/**",
				buildPkg.outputFiles,
			]
		}

		// Publishes the package as the OCI artifact
		// ghcr.io/waddle-social/waddle/chat-lib (sha-<short sha> and main) so
		// embedding sites such as rawkode.chat can deploy this exact build.
		publishLib: schema.#Task & {
			ci: github: permissions: packages: "write"
			hermetic: false
			command:  "bash"
			args: ["scripts/publish-lib.sh"]
			env: {
				CI_GITHUB_TOKEN: schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR: schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
			}
			dependsOn: [buildPkg]
		}

		stripSourcemaps: schema.#Task & {
			command: "bun"
			args: ["run", "sourcemaps:strip"]
			dependsOn: [build]
			inputs: [
				"package.json",
				"scripts/strip-sourcemaps.mjs",
				"dist/**",
			]
			outputs: [
				"dist/**",
			]
		}

		// Publishes the build waddle.chat just deployed as the OCI artifact
		// ghcr.io/waddle-social/waddle/chat-dist (sha-<short sha> and main), so
		// other deployments of the client, such as rawkode.chat, deploy this
		// exact build without building Waddle. It runs after deploy so that a
		// failed publish never holds back waddle.chat and only deployed builds
		// are published. Layout: scripts/publish-dist.sh.
		publishDist: schema.#Task & {
			ci: github: permissions: packages: "write"
			// Runs in the live checkout: it reads the build that deploy also
			// uses, and oras keeps its registry login under the host HOME.
			hermetic: false
			command:  "bash"
			args: ["scripts/publish-dist.sh"]
			env: {
				CI_GITHUB_TOKEN: schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR: schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
			}
			dependsOn: [deploy]
		}

		preview: schema.#Task & {
			command: "bun"
			args: ["x", "wrangler", "versions", "upload"]
			dependsOn: [stripSourcemaps]
			captures: previewUrl: {
				pattern: "Version Preview URL: (.+)"
			}
			outputs: [
				".wrangler/**",
			]
		}

		// The Faro collector is waddle.chat's runtime config, not part of the
		// published build (wrangler.jsonc vars land in dist/server/wrangler.json,
		// which other deployments such as rawkode.chat reuse), so it is passed
		// here. Unset values deploy telemetry off.
		deploy: schema.#Task & {
			command: "bash"
			args: ["-c", "bun x wrangler deploy --var \"FARO_URL:${FARO_URL:-}\" --var \"FARO_APP_NAME:${FARO_APP_NAME:-}\" --var \"FARO_ENVIRONMENT:${FARO_ENVIRONMENT:-}\""]
			dependsOn: [stripSourcemaps]
			inputs: [
				schema.#ModuleFiles & {paths: ["env.cue"]},
				"wrangler.jsonc",
				"dist/**",
			]
			outputs: [
				".wrangler/**",
			]
		}
	}

	services: chat: {
		dir: "chat"
		entrypoint: schema.#Command & {
			command: "bun"
			args: ["x", "wrangler", "dev", "--local", "--port", "4321"]
		}
		description: "Astro chat frontend (Wrangler local dev)"
		readiness: {
			kind: "port"
			port: 4321
		}
		watch: {
			paths: ["src/**", "public/**"]
			ignore: ["node_modules/**", "dist/**"]
		}
		logs: color: "cyan"
	}
}

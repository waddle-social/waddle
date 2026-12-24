package cuenv

import (
	"github.com/cuenv/cuenv/schema"
	wc "github.com/waddle-social/waddle/ci/contributors"
)

// Waddle for Linux (GTK4 + libadwaita). Its own Cargo workspace and its own
// dev shell (`devShells.<system>.linux`), so GTK never enters the server's
// builds. See claude/linux-client-plan.md.
let _rustInputs = [
	"Cargo.toml",
	"Cargo.lock",
	"rust-toolchain.toml",
	"src/**",
	"data/**",
	// [patch.crates-io] livekit-net path dependency.
	"vendor/**",
	schema.#ModuleFiles & {paths: [
		"flake.nix",
		"flake.lock",
		// The shared core and the protocol facade, by path.
		"server/Cargo.toml",
		"server/crates/waddle-client-session/**",
		"server/crates/waddle-xmpp-client-ffi/**",
		"server/crates/waddle-xmpp-client/**",
		"server/crates/waddle-xmpp-core/**",
	]},
]

schema.#Project & {
	name: "waddle-linux"

	runtime: {
		type:   "nix"
		flake:  "../.."
		output: "linux"
	}

	cache: remote: wc.#NamespaceRemoteCache
	contexts: nixSandbox: schema.#TaskFilter & {name: "validateData"}
	env: context: nixSandbox: wc.#NixSandboxScratch

	ci: providers: ["github"]
	ci: contributors: [
		wc.#Nix,
		wc.#Cachix,
		wc.#NamespaceBazelCache,
		wc.#CuenvRelease,
	]

	ci: provider: github: {
		runner: "namespace-profile-linux-x86"
		runners: arch: {
			"linux-x64": "namespace-profile-linux-x86"
			amd64:       "namespace-profile-linux-x86"
		}
	}

	ci: pipelines: {
		default: {
			// A push to main publishes or deploys: let a running one finish.
			concurrency: cancelInProgress: false
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: permissions: {contents: "read", "id-token": "write"}
			"tasks": [tasks.fmt, tasks.clippy, tasks.test, tasks.validateData, tasks.nixBuild]
		}
		pullRequest: {
			when: manual: true
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {contents: "read", "id-token": "write"}
			"tasks": [tasks.checkCiDrift, tasks.fmt, tasks.validateData]
		}
		queueChecks: {
			when: manual: true
			// GitHub-hosted: these checks run seconds to minutes, and the Namespace
			// pool (64 vCPU) queued them behind main publish jobs for 10+ minutes.
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {contents: "read", "id-token": "write"}
			"tasks": [tasks.clippy, tasks.test]
		}
	}

	tasks: {
		// Evaluates the whole CUE module and compares the committed workflows, so it
		// runs in the checkout: an execution root of declared inputs has no cue.mod.
		checkCiDrift: schema.#Task & {
			hermetic: false
			command:  "cuenv"
			args: ["sync", "ci", "--check", "-p", "."]
			inputs: ["env.cue", schema.#ModuleFiles & {paths: [".github/workflows/waddle-linux-default.yml", ".github/workflows/waddle-linux-pullrequest.yml", ".github/workflows/waddle-linux-queuechecks.yml"]}]
		}

		fmt: schema.#Task & {
			command: "cargo"
			args: ["fmt", "--check"]
			inputs: _rustInputs
		}

		// Same posture as the server: warnings are errors.
		clippy: schema.#Task & {
			command: "cargo"
			args: ["clippy", "--locked", "--all-targets", "--", "-D", "warnings"]
			inputs: _rustInputs
		}

		test: schema.#Task & {
			command: "cargo"
			args: ["test", "--locked"]
			inputs: _rustInputs
		}

		// Builds the flake's `packages.<system>.linux`, the exact derivation
		// `nix build .#linux` produces for consumers, and on main pushes its
		// closure to waddle-social.cachix.org. The Cachix post-build hook does
		// not fire for builds started from a cuenv task, so the push is explicit.
		nixBuild: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-c", """
				set -euo pipefail
				out="$(nix build --print-build-logs --print-out-paths --no-link ../..#linux)"
				printf '%s\\n' "$out"
				# PRs never write the Cachix token, so its presence marks a push run.
				config="${XDG_CONFIG_HOME:-${HOME:-/root}/.config}/cachix/cachix.dhall"
				echo "cachix: config=$config present=$([ -s "$config" ] && echo yes || echo no)"
				if [ -s "$config" ]; then
				  # The setup action installs the CLI into the runner's Nix profile,
				  # which the task's environment does not put on PATH.
				  PATH="${HOME:-/home/runner}/.nix-profile/bin:$PATH"
				  printf '%s\\n' "$out" | cachix push waddle-social
				fi
				"""]
			inputs: _rustInputs
		}

		// The desktop entry and AppStream metadata Flathub and software
		// centres read.
		validateData: schema.#Task & {
			command: "bash"
			args: ["-c", "desktop-file-validate data/social.waddle.Waddle.desktop && appstreamcli validate --no-net data/social.waddle.Waddle.metainfo.xml"]
			cache: mode: "read-write"
			hermetic: sandbox: "auto"
			inputs: ["data/**", schema.#ModuleFiles & {paths: ["ci/cache/nix-shell-hook.sh"]}]
		}
	}
}

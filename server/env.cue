package cuenv

import (
	"list"
	"strings"
	"github.com/cuenv/cuenv/schema"
	c "github.com/cuenv/cuenv/contrib/contributors"
	xRust "github.com/cuenv/cuenv/contrib/rust"
	wc "github.com/waddle-social/waddle/ci/contributors"
)

let _rustInputs = [
	"Cargo.toml",
	"Cargo.lock",
	".config/nextest.toml",
	"rust-toolchain.toml",
	"crates/**",
	"extensions/**",
	"vendor/**",
	"scripts/**",
	"wit/**",
]

// Local Cargo consumers need the excluded dev dependency's source closure.
// Keep this separate from inputs that derive production publisher triggers.
let _cargoResolutionInputs = list.Concat([_rustInputs, [
	"experiments/native-fixture/**",
	"experiments/grant-fence/Cargo.toml",
]])

// The Namespace Rust tasks delegate from this server project to the root
// namespace package, which stages repository-level fixtures into its sandbox
// through a declared cross-project input.
let _namespaceRustTaskInputs = list.Concat([_rustInputs, [
	".cargo/**",
	"README.md",
	"capabilities.toml",
	"charts/waddle-server/**",
	schema.#ModuleFiles & {paths: [
		".rules.cue",
		"cue.mod/module.cue",
		"cuenv.lock",
		"env.cue",
		"flake.lock",
		"flake.nix",
		"namespace.cue",
		"ci/contributors/cache.cue",
		"ci/contributors/cuenv.cue",
		"ci/contributors/nix.cue",
		"infrastructure/waddle.cloud/env.cue",
		"infrastructure/waddle.cloud/gitops/waddle-server/postgresql-monitoring-ingress.yaml",
		"infrastructure/waddle.cloud/rules/mimir/waddle-reliability.yaml",
	]},
]])

// These inputs preserve publisher trigger policy. Nix delegator tasks run
// uncached in the live checkout: the flake filesets supply the complete
// dev-dependency closure to Nix's own sandbox and derivation cache.
let _nixInputs = [
	schema.#ModuleFiles & {paths: [
		"flake.nix",
		"flake.lock",
		// The nix test derivations copy the Mimir reliability rules into the
		// build tree for the #1436 registration drift guard, so rules edits
		// must re-run the Rust test lanes.
		"infrastructure/waddle.cloud/rules/mimir/waddle-reliability.yaml",
	]},
	"Cargo.toml",
	"Cargo.lock",
	".config/nextest.toml",
	"rust-toolchain.toml",
	"crates/**",
	"extensions/**",
	"vendor/**",
	"wit/**",
	"observer-release.json",
	"scripts/observer_release.py",
]

// cargo-nextest task template: xRust.#Test pins args[0] to "test", but the
// runner subcommand is "nextest run", so nextest tasks use schema.#Task.
let _nextestTask = schema.#Task & {
	command: "cargo"
	dir: from: "caller"
	inputs: _cargoResolutionInputs
}

let _chartInputs = ["charts/waddle-server/**"]
let _gitopsWaddleServerInputs = [
	schema.#ModuleFiles & {paths: [
		"infrastructure/waddle.cloud/gitops/waddle-server/**",
		"infrastructure/waddle.cloud/gitops/waddle-server-source.yaml",
		"infrastructure/waddle.cloud/gitops/kustomization-infra-waddle-server.yaml",
	]},
]

// Repository paths whose change must reach waddle-next as an operator build
// before a server image from the same commit does: the operator renders the
// server's Deployment. Every path triggers the operator's default pipeline,
// which publishes the artifact publishWaddleNextServerImage waits for
// (server/scripts/test_ci_trigger_inputs.py keeps them in step).
let _operatorRolloutPaths = [
	"operator/Cargo.toml",
	"operator/Cargo.lock",
	"operator/crates",
	"operator/config/crd",
	"infrastructure/waddle.cloud/gitops/waddle-operator",
]

// The short publish gates that the main pipeline runs in one job.
let _mainCheckNames = [
	"checkCiDrift",
	"checkSwitchableAlternativeProgram",
	"checkAlertRules",
	"checkXmppClientFfiBindings",
	"renderDeployment",
]
// Pull requests run the same short gates plus the format check in one job.
let _pullRequestCheckNames = list.Concat([_mainCheckNames, ["nixFmt"]])

// One job for several short tasks: they take one runner and one Nix, cache
// and cuenv setup. Every task runs even after an earlier one fails, and the
// job fails if any did.
let _batchArgs = {
	#names: [...string]
	out: ["-uo", "pipefail", "-c", #"""
		failed=()
		for check in \#(strings.Join(#names, " ")); do
		  echo "::group::${check}"
		  cuenv task "${check}" || failed+=("${check}")
		  echo "::endgroup::"
		done
		if (( ${#failed[@]} )); then
		  echo "Failed checks: ${failed[*]}" >&2
		  exit 1
		fi
		"""#]
}
let _deploymentInputs = ["deployment.cue", "observer-release.json", "scripts/observer_release.py", "scripts/test_observer_release.py"]

schema.#Project & {
	name: "waddle-server"

	runtime: {
		type:  "nix"
		flake: ".."
	}

	let _t = tasks

	cache: remote: wc.#NamespaceRemoteCache

	ci: providers: ["github"]
	ci: contributors: [
		wc.#Nix,
		wc.#FlakeHubCache,
		wc.#Hestia,
		wc.#NamespaceBazelCache,
		wc.#CuenvRelease,
		c.#OnePassword,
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
		// The codec has its own workspace and must be checked without adding it
		// to production tests, dependency graphs, or publishing task lists.
		authzIdCodec: {
			mode:        "expanded"
			derivePaths: true
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				contents:   "read"
				"id-token": "write"
			}
			tasks: [_t.checkAuthzIdCodec]
		}
		default: {
			mode: "expanded"
			concurrency: cancelInProgress: false
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: {
				// cuenv has no per-task runner, so one expression selects it
				// from the job's dependencies. A job that does not wait for
				// fmt runs on the privileged 32-core builder: that is
				// nixTestLocal, the longest gate, which therefore asks for
				// its runner the moment the workflow starts, and fmt itself,
				// which takes about a minute. Every other job waits for fmt
				// and uses the normal profile. The JSON round trip permits a
				// lookup of a dependency the job does not have; CI checks the
				// generated graph and its default-success gates.
				//
				// The profile runner is privileged too: unprivileged, Nix
				// silently disables its build sandbox and builds each
				// derivation in a random directory, and Cargo (whose crate
				// identity includes the workspace path) then recompiles every
				// workspace member instead of reusing the member layers.
				runner: #"${{ fromJSON(fromJSON(toJSON(needs)).fmt.result == '' && '["nscloud-ubuntu-24.04-amd64-32x64-with-features","namespace-features:container.privileged=true;job.priority=1"]' || '["namespace-profile-linux-x86;container.privileged=true"]') }}"#
				permissions: {
					"id-token":      "write"
					packages:        "write"
					"pull-requests": "none"
				}
			}
			// Each job queues for a runner and repeats the Nix, cache and
			// cuenv setup, so the short checks share one job (mainChecks).
			// The compile-heavy gates stay separate so that they overlap.
			tasks: [
				_t.fmt,
				_t.mainChecks,
				_t.mainClippy,
				_t.mainTest,
				_t.mainDoctest,
				_t.mainBuildImageStream,
				_t.mainBuildExtensionModules,
				// Publish evidence: the shard-lane helper contracts, then the
				// Postgres + all-features shards with the
				// required-cluster-tests.txt executed-name check (#1796).
				_t.nixTestLocal,
				_t.publishContainerImage,
				_t.publishWaddleNextServerImage,
			]
		}
		pullRequest: {
			when: manual: true
			mode: "expanded"
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [_t.pullRequestChecks]
		}
		// The integration planner runs these builds on the merge group's SHA.
		queueChecks: {
			when: manual: true
			mode: "expanded"
			provider: github: runner:      "ubuntu-24.04"
			provider: github: permissions: {contents: "read", "id-token": "write"}
			tasks: [
				_t.nixClippy, _t.nixDoctest,
				_t.nixBuildExtensionModules, _t.nixBuildCi, _t.nixBuildImageStream,
			]
		}
		// Native PostgreSQL characterization is independent of image publishing.
		// It gates nothing, so it runs after merge and on request, on a
		// GitHub runner: Namespace capacity is left to the lanes that gate
		// pull requests and publishing.
		roomChildContract: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [_t.roomChildContractPostgres]
		}
		// Test-only native experiment: do not add these inputs to the image
		// publishing pipeline or its deployment-revision authority.
		federationGrantFence: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [_t.federationGrantFenceProof]
		}
		// Runs after merge and on request. Its build closure repeats the
		// pull-request image, clippy and fmt builds, and the proof gates
		// nothing, so pull requests do not run it.
		parentMoveNative: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [_t.parentMoveNativeProof, _t.parentMoveNativeBuildClosure]
		}
		// Native SQL subscriber-capture characterization; no publishing task.
		// Scheduled like roomChildContract, for the same reason.
		spaceFanoutContract: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token": "write"
				contents:   "read"
			}
			tasks: [_t.spaceFanoutContractPostgres]
		}
		namespaceRustChecks: {
			mode:        "expanded"
			derivePaths: true
			when: manual: true
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			// The queue runs the default-feature, no-Postgres suite; mainTest
			// repeats that configuration on the revision eligible to publish.
			// Privileged so the Nix sandbox works and member layers are reused.
			provider: github: runner: "namespace-profile-linux-x86;container.privileged=true"
			tasks: [_t.nixDefaultTest]
		}
		// The manual-only rustTests workflow (workflow_dispatch) runs the same
		// archives and shards; it is generated from ci/rust-tests/workflow.cue.
		rootSync: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [_t.rootSyncChecks]
		}
		xmppCompliance: {
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				packages:        "read"
				"pull-requests": "none"
			}
			tasks: [
				_t.nixXmppUnitTests,
				_t.nixXmppXepIntegration,
			]
		}
		xmppServerCompliance: {
			// The Postgres, all-features shards (nixTestLocal in the default
			// pipeline) run these server tests after merge and gate image
			// publishing, so this lane runs after merge and on request. The measured source compile is
			// 4m13 on Namespace versus 12m47 on GitHub's standard runner;
			// nothing waits for this lane, so it takes the slower runner
			// and leaves Namespace capacity to the publishing pipeline.
			mode: "expanded"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: {
				runner:      "ubuntu-24.04"
				permissions: ci.pipelines.xmppCompliance.provider.github.permissions
			}
			tasks: [_t.nixXmppServerTests]
		}
	}

	tasks: {
		roomChildContractPostgres: schema.#Task & {
			// Provision an isolated native database and require the dedicated
			// tests; an absent prerequisite must fail this lane.
			hermetic: false
			command:  "bash"
			args: ["experiments/room-child/run-native.sh"]
			inputs: list.Concat([_nixInputs, ["experiments/room-child/**"]])
		}
		federationGrantFenceProof: schema.#Task & {
			// This native experiment needs a live checkout, Nix, /proc and
			// isolated local PostgreSQL and SpiceDB processes; it cannot run
			// inside the Nix build sandbox.
			hermetic: false
			command:  "bash"
			args: ["experiments/grant-fence/run-native.sh"]
			inputs: [
				"experiments/grant-fence/**",
				"experiments/native-fixture/**",
				schema.#ModuleFiles & {paths: ["flake.lock", "flake.nix"]},
				"rust-toolchain.toml",
			]
		}

		parentMoveNativeProof: schema.#Task & {
			// This native experiment needs a live checkout, Nix, /proc and
			// isolated local PostgreSQL and SpiceDB processes; it cannot run
			// inside the Nix build sandbox.
			hermetic: false
			command:  "bash"
			args: ["experiments/parent-move/run-native.sh"]
			inputs: [
				"crates/**",
				"Cargo.toml",
				"Cargo.lock",
				"vendor/**",
				"experiments/parent-move/**",
				"experiments/grant-fence/Cargo.toml",
				"experiments/grant-fence/native.nix",
				"experiments/grant-fence/Cargo.lock",
				"experiments/native-fixture/**",
				schema.#ModuleFiles & {paths: ["flake.lock", "flake.nix"]},
				"rust-toolchain.toml",
			]
		}

		parentMoveNativeBuildClosure: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--no-link", "../#waddle-server", "../#checks.x86_64-linux.waddle-server-clippy", "../#checks.x86_64-linux.waddle-server-fmt"]
			inputs: list.Concat([_nixInputs, _cargoResolutionInputs, ["experiments/parent-move/**", "experiments/grant-fence/src/**", "experiments/grant-fence/tests/**", schema.#ModuleFiles & {paths: ["namespace.cue"]}]])
		}

		checkAuthzIdCodec: schema.#Task & {
			// Cargo needs the host cache; the inherited Nix runtime supplies Rust
			// from rust-toolchain.toml. No production build or publishing task.
			hermetic: false
			command:  "bash"
			args: ["-euo", "pipefail", "-c", """
				cd experiments/authz-id-codec
				cargo test --locked
				cargo clippy --all-targets --locked -- -D warnings
				cargo fmt --check
				"""]
			inputs: [
				"experiments/authz-id-codec/**",
				"rust-toolchain.toml",
				".cargo/**",
				schema.#ModuleFiles & {paths: [
					"flake.nix",
					"flake.lock",
					"cuenv.lock",
					"env.cue",
					"ci/contributors/cuenv.cue",
					"ci/contributors/nix.cue",
				]},
			]
		}

		spaceFanoutContractPostgres: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["experiments/space-fanout/run-native.sh"]
			inputs: list.Concat([_nixInputs, [".cargo/**", "experiments/space-fanout/**"]])
		}

		checkCiDrift: schema.#Task & {
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					cd ..
					# Discovery must not omit projects when CUE evaluation fails.
					# cuenv 0.55 info returns success with partial discovery.
					project_files="$(mktemp)"
					trap 'rm -f "$project_files"' EXIT
					git ls-files -z -- ':(glob)**/env.cue' > "$project_files"
					test -s "$project_files"
					# Local lock checks preserve siblings, so reject deleted-project entries too.
					PROJECT_FILES="$project_files" bun -e 'const files = (await Bun.file(process.env.PROJECT_FILES).text()).split("\0").filter(Boolean); const paths = new Set(files.map(file => file === "env.cue" ? "." : file.slice(0, -8))); const lock = Bun.TOML.parse(await Bun.file("cuenv.lock").text()); for (const path of Object.keys(lock.runtimes ?? {})) if (!paths.has(path)) throw new Error(`Runtime lock references untracked project: ${path}`);'
					overall_status=0
					while IFS= read -r -d '' file; do
					  [[ "$file" != env.cue ]] || continue
					  project="$(dirname "$file")"
					  if ! cuenv sync ci --check -p "$project"; then
					    overall_status=1
					  fi
					  if ! cuenv sync lock --check -p "$project"; then
					    overall_status=1
					  fi
					done < "$project_files"
					if ! bash scripts/sync-rust-tests.sh --check; then
					  overall_status=1
					fi
					if ! bash scripts/sync-cache-benchmark.sh --check; then
					  overall_status=1
					fi
					if ! bash scripts/sync-runner-benchmark.sh --check; then
					  overall_status=1
					fi
					if ! bun scripts/integration-ci.ts --check; then
					  overall_status=1
					fi
					# Exercise the planner and adapter before main publishes.
					if ! bun test scripts/integration-ci.test.ts; then
					  overall_status=1
					fi
					if ! python3 scripts/test_integration_ci_project.py; then
					  overall_status=1
					fi
					if ! python3 scripts/test_cuenv_bootstrap.py; then
					  overall_status=1
					fi
					# checkCiDrift is itself a direct publication gate. Verify the
					# generated runner selector and both other direct gates here,
					# independently of the helper job whose edge is under test.
					if ! python3 server/scripts/test_default_publish_graph.py; then
					  overall_status=1
					fi
					# Only the checkAllCiDrift task (rootSync pipeline) sets this: the
					# guard's inputs are globs that would wake the billed server
					# pipeline if checkCiDrift declared them.
					if [[ "${WADDLE_CI_INPUT_GUARD:-}" == 1 ]]; then
					  if ! python3 server/scripts/test_ci_trigger_inputs.py; then
					    overall_status=1
					  fi
					fi
					exit "${overall_status}"
				"""#]
			inputs: [
				"env.cue",
				"deployment.cue",
				"scripts/test_default_publish_graph.py",
				schema.#ModuleFiles & {paths: [
					".github/workflows/hestia-cache-gc.yml",
					"ci/contributors/cache.cue",
					"ci/contributors/cuenv.cue",
					"ci/contributors/nix.cue",
					"scripts/integration-ci-project.py",
					"scripts/integration-ci.test.ts",
					"scripts/integration-ci.ts",
					"scripts/test_integration_ci_project.py",
					"scripts/test_cuenv_bootstrap.py",
					".github/workflows/waddle-integration.yml",
					"ci/rust-tests/**",
					"scripts/sync-rust-tests.sh",
					"ci/cache-benchmark/**",
					"scripts/ci-cache-benchmark.py",
					"scripts/sync-cache-benchmark.sh",
					"scripts/test-ci-cache-benchmark.py",
					".github/workflows/waddle-ci-cache-benchmark.yml",
					"ci/runner-benchmark/**",
					"scripts/sync-runner-benchmark.sh",
					".github/workflows/waddle-ci-runner-benchmark.yml",
					".github/workflows/waddle-server-authzidcodec.yml",
					".github/workflows/waddle-server-default.yml",
					".github/workflows/waddle-server-federationgrantfence.yml",
					".github/workflows/waddle-server-queuechecks.yml",
					".github/workflows/waddle-server-namespacerustchecks.yml",
					".github/workflows/waddle-server-parentmovenative.yml",
					".github/workflows/waddle-server-pullrequest.yml",
					".github/workflows/waddle-server-roomchildcontract.yml",
					".github/workflows/waddle-server-rootsync.yml",
					".github/workflows/waddle-server-rusttests.yml",
					".github/workflows/waddle-server-spacefanoutcontract.yml",
					".github/workflows/waddle-server-xmppcompliance.yml",
					".github/workflows/waddle-server-xmppservercompliance.yml",
					"cue.mod/module.cue",
				]},
			]
		}

		// checkCiDrift's inputs derive to server-relative triggers, so a PR that
		// changes only another project's CUE or generated workflow (for example
		// infrastructure/waddle.cloud) was never drift-checked before merge. Run
		// the same all-projects check from the cheap rootSync pipeline, triggered
		// by every project's env.cue and every generated waddle workflow, without
		// starting the server's publish pipeline.
		checkAllCiDrift: schema.#Task & {
			hermetic: false
			command:  tasks.checkCiDrift.command
			args:     tasks.checkCiDrift.args
			env: WADDLE_CI_INPUT_GUARD: "1"
			// Globs on purpose: this lane runs on a free runner, and these are the
			// roots server/scripts/test_ci_trigger_inputs.py reads, so a new project,
			// workflow, rules file, Android module, Apple test or crate manifest
			// wakes it before the guard can fail a publish run.
			inputs: list.Concat([tasks.checkCiDrift.inputs, [
				schema.#ModuleFiles & {paths: [
					"**/env.cue",
					".github/workflows/*.yml",
					"infrastructure/waddle.cloud/rules/mimir/*.yaml",
					"apps/android/**/build.gradle.kts",
					"apps/android/**/src/**",
					"apps/apple/**",
					"scripts/*",
					"ci/contributors/*.cue",
					"apps/linux/Cargo.toml",
					"server/Cargo.toml",
					"server/crates/*/Cargo.toml",
					"server/scripts/test_ci_trigger_inputs.py",
				]},
			]])
		}

		checkRootSyncDrift: schema.#Task & {
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					cuenv sync vcs
					cuenv sync --check -p ..
					git -C .. diff --exit-code -- .
				"""#]
			inputs: [
				schema.#ModuleFiles & {paths: [
					"env.cue",
					"cuenv.lock",
					".rules.cue",
					".gitignore",
					"ci/contributors/cache.cue",
					"ci/contributors/cuenv.cue",
					"ci/contributors/nix.cue",
				]},
			]
		}

		checkSwitchableAlternativeProgram: schema.#Task & {
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					cuenv sync vcs
					tracker=../docs/planning/switchable-alternative.md
					test -f capabilities.toml
					test -f ../docs/product/critical-journeys.json
					test -f ../docs/product/gate-evidence.json
					for gate in 0 1 2 3 4 5; do
					  test "$(grep -c "^## Gate ${gate} —" "${tracker}")" -eq 1
					done
					test "$(grep -Ec '^\| [0-5] \| (planned|in-progress|blocked|complete) \|' "${tracker}")" -eq 6
					test "$(grep -Ec '^\*\*Current gate: (Gate [0-5]|Program complete)\*\*$' "${tracker}")" -eq 1
					journey_status="$(bun -e 'const contract = await Bun.file("../docs/product/critical-journeys.json").json(); console.log(contract.journeyStatus)')"
					if grep -q '^\*\*Current gate: Program complete\*\*$' "${tracker}"; then
					  test "$(grep -Ec '^\| [0-5] \| complete \|' "${tracker}")" -eq 6
					  test "$(grep -Ec '^\| [0-5] \| in-progress \|' "${tracker}")" -eq 0
					  test "${journey_status}" = ready
					else
					  test "$(grep -Ec '^\| [0-5] \| in-progress \|' "${tracker}")" -eq 1
					  current_gate="$(grep '^\*\*Current gate: Gate [0-5]\*\*$' "${tracker}" | grep -Eo '[0-5]')"
					  grep -q "^| ${current_gate} | in-progress |" "${tracker}"
					  for gate in 0 1 2 3 4 5; do
					    status="$(grep "^| ${gate} |" "${tracker}" | cut -d '|' -f 3 | xargs)"
					    if [ "${gate}" -lt "${current_gate}" ]; then
					      test "${status}" = complete
					    elif [ "${gate}" -gt "${current_gate}" ]; then
					      test "${status}" = planned -o "${status}" = blocked
					    fi
					  done
					fi
					for gate in 2 3 4; do
					  tracker_status="$(grep "^| ${gate} |" "${tracker}" | cut -d '|' -f 3 | xargs)"
					  evidence_status="$(GATE="${gate}" bun -e 'const contract = await Bun.file("../docs/product/critical-journeys.json").json(); console.log(contract.gateReadiness[process.env.GATE])')"
					  if [ "${tracker_status}" = complete ]; then
					    test "${evidence_status}" = ready
					  elif [ "${evidence_status}" = ready ]; then
					    echo "Gate ${gate} journey evidence cannot be ready before the tracker gate is complete" >&2
					    exit 1
					  fi
					done
					for gate in 0 1 5; do
					  tracker_status="$(grep "^| ${gate} |" "${tracker}" | cut -d '|' -f 3 | xargs)"
					  evidence_status="$(GATE="${gate}" bun -e 'const ledger = await Bun.file("../docs/product/gate-evidence.json").json(); console.log(ledger.gates[process.env.GATE].status)')"
					  if [ "${tracker_status}" = complete ]; then
					    test "${evidence_status}" = ready
					  elif [ "${evidence_status}" = ready ]; then
					    echo "Gate ${gate} evidence cannot be ready before the tracker gate is complete" >&2
					    exit 1
					  fi
					done
					while IFS= read -r row; do
					  echo "${row}" | grep -Eq '\[[^]]+\]\([^)]+\)'
					  if echo "${row}" | grep -Eq 'pending|[[:space:]][—-][[:space:]]'; then
					    echo "completed program gates must link durable non-pending evidence" >&2
					    exit 1
					  fi
					done < <(grep '^| [0-5] | complete |' "${tracker}" || true)
					bun test ../tests/critical-journeys.test.ts
				"""#]
			inputs: [
				"capabilities.toml",
				"crates/**/tests/**",
				"crates/waddle-server/src/server/routes/websocket/tests/**",
				"crates/waddle-server/tests/server_capability_manifest.rs",
				"env.cue",
				schema.#ModuleFiles & {paths: [
					"apps/apple/WaddleKit/Tests/**",
					"chat/tests/**",
					"docs/evidence/**",
					"docs/product/critical-journeys.json",
					"docs/product/gate-evidence.json",
					"docs/product/performance-profile.json",
					"docs/planning/switchable-alternative.md",
					"tests/**",
					"cuenv.lock",
				]},
				// xeps/ is a nested VCS checkout (gitignored, materialised by
				// `cuenv sync vcs`): a file reference cannot enter it, and its
				// files never appear in a diff of this repository.
			]
		}

		// Alert evidence (#2046 W1.12): promtool checks and unit tests for
		// every Mimir rule file, then the OTLP contract that pushes the
		// Rust-pinned instrument names and units (the two fixtures below)
		// through Prometheus's real OTLP translator and requires the
		// Prometheus names the alert rules read. It lives here, not only in
		// the cloud project, because a fixture, unit or Prometheus (flake)
		// change ships with this image: these expanded pipelines run every
		// listed task as its own job whenever the derived trigger paths
		// match, so the module-file inputs select it. Reads the rules from the
		// live checkout, so not hermetic.
		checkAlertRules: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					prometheus_bin="$(command -v prometheus)"
					PROMETHEUS_BIN="${prometheus_bin}" sh ../infrastructure/waddle.cloud/rules/tests/run.sh
					echo "Alert rule tests and OTLP name contract pass."
				"""#]
			inputs: [
				// Rule and shipped metric-contract changes trigger the server
				// lanes. Tests-only edits run through cloud rulesTest instead;
				// this non-hermetic task still reads the current tests whenever
				// an image publication runs.
				"crates/waddle-server/src/clustering/alert_metric_contract.json",
				"crates/waddle-xmpp/src/telemetry/push_gauge_contract.json",
				schema.#ModuleFiles & {paths: [
					"infrastructure/waddle.cloud/rules/mimir/*.yaml",
					"flake.nix",
					"flake.lock",
				]},
			]
		}

		nixFmt: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-fmt"]
			inputs: _nixInputs
		}

		nixClippy: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-clippy"]
			inputs: _nixInputs
		}

		// Nix realises dependency artifacts in this same job. The 64 GB
		// builder has room for four compilers plus cache uploads, avoiding
		// another runner queue between dependency warming and compilation.
		nixTestArchive: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
				set -euo pipefail
				archive="$(bash scripts/build-nextest-archive.sh)"
				mkdir -p .ci/nextest-archive
				for partition in 1 2 3 4; do
				  output="$(nix eval --raw "../#waddle-server-test-archive.shard${partition}.outPath")"
				  bash scripts/nextest-archive-transfer.sh export "$output" ".ci/nextest-archive/shard-${partition}" "$partition"
				done
				cp "$archive/ci-performance/cargo-timing.html" .ci/nextest-archive/cargo-timing.html
				cp "$archive/partition-coverage.json" .ci/nextest-archive/partition-coverage.json
				cp "$archive/plan.json" .ci/nextest-archive/plan.json
				"""#]
			// Keep the former combined PR workflow's full trigger coverage.
			inputs: list.Concat([
				_nixInputs,
				["scripts/build-nextest-archive.sh", "scripts/test_build_nextest_archive.py",
					"scripts/run-nextest-shards.sh", "scripts/run_nextest_shards.py",
					"scripts/qualification-shards.nix", "scripts/test_run_nextest_shards.py",
					"scripts/verify_candidate_snapshot.py",
					"scripts/pin-nextest-shard.py", "scripts/test_pin_nextest_shard.py",
					"scripts/plan_nextest_binary_shards.py", "scripts/test_plan_nextest_binary_shards.py",
					"scripts/nextest-archive-transfer.sh", "scripts/check_nextest_shards.py",
					"scripts/test_nextest_archive_transfer.py", "scripts/test_check_nextest_shards.py",
					"scripts/check_required_tests.py", "scripts/test_check_required_tests.py",
					"scripts/check-test-postgres-env.py", "scripts/test_check_test_postgres_env.py",
					"scripts/check-ingress-typed-entry.py", "scripts/test_check_ingress_typed_entry.py",
					"scripts/ingress-typed-entry-allowlist.txt",
					"scripts/check-ci-helper-contracts.sh",
					".config/required-cluster-tests.txt",
					schema.#ModuleFiles & {paths: ["scripts/ci-timings.py", "tests/ci-timings-test.py"]}],
				tasks.checkCiDrift.inputs,
				tasks.checkSwitchableAlternativeProgram.inputs,
				tasks.checkXmppClientFfiBindings.inputs,
				tasks.renderDeployment.inputs,
			])
			outputs: ["server/.ci/nextest-archive"]
			hermetic: false
		}

		// Contract tests for the shard lane's helpers (required-test check,
		// shard planning, archive transfer) and the Postgres test-environment
		// structure check. The manual rustTests workflow runs the same script
		// before compiling, and on main nixTestLocal runs it first.
		ciHelperContracts: schema.#Task & {
			// Reads ../tests and ../scripts from the live checkout.
			hermetic: false
			command:  "bash"
			args: ["scripts/check-ci-helper-contracts.sh"]
			inputs: list.Concat([_nixInputs, [
				"scripts/**",
				".config/required-cluster-tests.txt",
				schema.#ModuleFiles & {paths: ["scripts/ci-timings.py", "tests/ci-timings-test.py"]},
			]])
		}

		// The immutable archives and four sandboxed shards stay on one
		// 32-core builder. The runner enforces eight disjoint CPUs per shard.
		// cuenv 0.57.3 emits no timeout-minutes for the main-pipeline job (it
		// gates publish), so the lane bounds itself inside the PR job's 60
		// minutes; a timeout fails the lane with diagnostics instead of
		// holding publish for GitHub's six-hour default. The manual rustTests
		// workflow runs this command after its own helper-contract step.
		nixTestShards: schema.#Task & {
			command: "timeout"
			args: ["--kill-after=2m", "55m", "bash", "scripts/run-nextest-shards.sh"]
			inputs: tasks.nixTestArchive.inputs
			outputs: ["server/.ci/nextest-archive"]
			hermetic: false
		}

		// The main pipeline's publish evidence: the helper contracts, then
		// the bounded shard lane, in one job. The contracts take under two
		// minutes; as a separate job they made the longest gate wait for a
		// second runner before it could ask for its own.
		nixTestLocal: schema.#Task & {
			command: "bash"
			args: ["-euo", "pipefail", "-c", "bash scripts/check-ci-helper-contracts.sh && exec \(strings.Join(list.Concat([[tasks.nixTestShards.command], tasks.nixTestShards.args]), " "))"]
			inputs: list.Concat([tasks.ciHelperContracts.inputs, tasks.nixTestShards.inputs])
			outputs:  tasks.nixTestShards.outputs
			hermetic: false
		}

		// Preserve the complete inventory and stable all-shards success gate.
		nixTest: schema.#Task & {
			command: "bash"
			args: ["-c", "echo 'All four test shards and inventory checks passed.'"]
			inputs: tasks.nixTestArchive.inputs
			dependsOn: [tasks.nixTestLocal]
		}

		nixDoctest: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-doctest"]
			inputs: _nixInputs
		}

		nixBuildCi: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-ci-build"]
			inputs: _nixInputs
		}

		// Builds the release image that ships to prod (`packages.waddle-server`
		// wrapped as `waddle-server-image-stream`, fat-LTO `release` profile over
		// `serverPackageSrc`). Every other PR nix gate builds `checks.*` with the
		// `ci`/`ci-test` profiles, so without this lane the shipped codegen and
		// packaging path are first exercised by the main-only
		// `publishContainerImage` (#1764).
		nixBuildImageStream: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#waddle-server-image-stream"]
			inputs: _nixInputs
		}

		nixBuildExtensionModules: schema.#Task & {
			hermetic: false
			command:  "nix"
			// The runtime check depends on the exact six-module WASM bundle.
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-extension-runtime"]
			inputs: _nixInputs
		}

		fmt: xRust.#Fmt & {
			// Cargo loads the local fixture workspace. Run uncached in the live
			// checkout without widening the production publisher triggers.
			hermetic: false
			args: ["fmt", "--all", "--", "--check"]
			inputs: _rustInputs
		}

		clippy: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-euo", "pipefail", "-c", "cd .. && exec cuenv task --package namespace clippy"]
			inputs: _namespaceRustTaskInputs
		}

		test: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-euo", "pipefail", "-c", "cd .. && exec cuenv task --package namespace test"]
			inputs: _namespaceRustTaskInputs
		}

		// The default-feature, no-Postgres suite of `test` as an x86_64-linux
		// Nix check, for CI. Third-party dependencies and unchanged workspace
		// member layers come from cached artifacts, so a server-only change
		// compiles one crate instead of all 675 packages, and main reuses
		// the result a merge group built for the same tree. `test` stays the
		// plain Cargo task for local runs on any host.
		nixDefaultTest: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "--print-out-paths", "--option", "sandbox", "true", "--option", "sandbox-fallback", "false", "../#checks.x86_64-linux.waddle-server-default-test"]
			inputs: _namespaceRustTaskInputs
		}

		// nextest cannot run doctests; keep them verified via cargo test --doc.
		doctest: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-euo", "pipefail", "-c", "cd .. && exec cuenv task --package namespace doctest"]
			inputs: _namespaceRustTaskInputs
		}

		// The main pipeline's short publish gates in one job.
		mainChecks: schema.#Task & {
			hermetic: false
			command:  "bash"
			args:     (_batchArgs & {#names: _mainCheckNames}).out
			inputs: list.Concat([for name in _mainCheckNames {tasks[name].inputs}])
			dependsOn: [tasks.fmt]
		}

		pullRequestChecks: schema.#Task & {
			hermetic: false
			command:  "bash"
			args:     (_batchArgs & {#names: _pullRequestCheckNames}).out
			inputs: list.Concat([for name in _pullRequestCheckNames {tasks[name].inputs}])
		}

		rootSyncChecks: schema.#Task & {
			hermetic: false
			command:  "bash"
			args:     (_batchArgs & {#names: ["checkAllCiDrift", "checkRootSyncDrift"]}).out
			inputs: list.Concat([tasks.checkAllCiDrift.inputs, tasks.checkRootSyncDrift.inputs])
		}

		// The main pipeline's compile-heavy publish gates. They are the
		// tasks pull requests run, plus a dependency on fmt: the runner
		// expression of the default pipeline keys on that dependency, and
		// declaring it on the shared tasks would add an fmt job to every
		// pull-request pipeline that lists them.
		//
		// mainClippy builds the Nix Clippy check that merge groups build: the
		// same workspace, features, lints and structure scripts, with
		// dependencies and unchanged workspace members from cached artifacts
		// rather than an empty target directory. It keeps the namespace
		// task's inputs, which define this pipeline's triggers.
		mainClippy: schema.#Task & {
			hermetic: false
			command:  tasks.nixClippy.command
			args:     tasks.nixClippy.args
			inputs:   tasks.clippy.inputs
			dependsOn: [tasks.fmt]
		}

		mainTest: schema.#Task & {
			hermetic: false
			command:  tasks.nixDefaultTest.command
			args:     tasks.nixDefaultTest.args
			inputs:   tasks.nixDefaultTest.inputs
			dependsOn: [tasks.fmt]
		}

		// The Nix doctest check that pull requests build: the same workspace
		// and features as the namespace doctest task, with dependencies from
		// the shared artifact. When main's tree is the one a pull request
		// already checked, the result comes from the cache.
		mainDoctest: schema.#Task & {
			hermetic: false
			command:  tasks.nixDoctest.command
			args:     tasks.nixDoctest.args
			inputs:   tasks.nixDoctest.inputs
			dependsOn: [tasks.fmt]
		}

		mainBuildImageStream: schema.#Task & {
			hermetic: false
			command:  tasks.nixBuildImageStream.command
			args:     tasks.nixBuildImageStream.args
			inputs:   tasks.nixBuildImageStream.inputs
			dependsOn: [tasks.fmt]
		}

		mainBuildExtensionModules: schema.#Task & {
			hermetic: false
			command:  tasks.nixBuildExtensionModules.command
			args:     tasks.nixBuildExtensionModules.args
			inputs:   tasks.nixBuildExtensionModules.inputs
			dependsOn: [tasks.fmt]
		}

		checkXmppClientFfiBindings: schema.#Task & {
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			args: ["scripts/check-xmpp-client-ffi-bindings.sh"]
			inputs: list.Concat([
				_rustInputs,
				[
					schema.#ModuleFiles & {paths: ["apps/apple/Waddle/RustClient/Generated/**"]},
				],
			])
		}

		buildCi: xRust.#Build & {
			args: ["build", "--profile", "ci", "--locked", "--package", "waddle-server"]
			inputs: _cargoResolutionInputs
			outputs: ["target/ci/waddle-server"]
			dependsOn: [tasks.fmt, tasks.clippy, tasks.test, tasks.doctest]
		}

		buildRelease: xRust.#Build & {
			args: ["build", "--release", "--locked", "--package", "waddle-server"]
			inputs: _cargoResolutionInputs
			outputs: ["target/release/waddle-server"]
			dependsOn: [tasks.fmt, tasks.clippy, tasks.test, tasks.doctest]
		}

		buildExtensionModules: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					nix_system="$(nix eval --impure --raw --expr builtins.currentSystem)"
					extension_bundle="$(nix build --print-out-paths --no-link "../#checks.${nix_system}.waddle-server-extension-modules")"
					mkdir -p target/wasm32-wasip2/release
					for module in link_board ai_chatbot decision_polls github jev_judgments; do
					  test -s "${extension_bundle}/wasm/${module}.wasm"
					  install -m 0644 "${extension_bundle}/wasm/${module}.wasm" "target/wasm32-wasip2/release/${module}.wasm"
					done
				"""#]
			inputs: _nixInputs
			outputs: [
				"server/target/wasm32-wasip2/release/link_board.wasm",
				"server/target/wasm32-wasip2/release/ai_chatbot.wasm",
				"server/target/wasm32-wasip2/release/decision_polls.wasm",
				"server/target/wasm32-wasip2/release/github.wasm",
				"server/target/wasm32-wasip2/release/jev_judgments.wasm",
			]
			dependsOn: [tasks.fmt, tasks.clippy, tasks.test, tasks.doctest]
		}

		renderDeployment: schema.#Task & {
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail

					python3 -m unittest discover -s scripts -p 'test_cutover_*.py'
					python3 -m unittest discover -s scripts -p 'test_publish_chart.py'
					python3 -m unittest discover -s scripts -p 'test_chart_shutdown_budget.py'
					python3 -m unittest discover -s scripts -p 'test_observer_release.py'
					python3 -m unittest discover -s scripts -p 'test_operator_rollout_gate.py'

					# Fail before merge when the chart changed but its version did not.
					check_chart_package="$(helm package charts/waddle-server -d target/charts | awk '{print $NF}')"
					python3 scripts/publish_chart.py --check "${check_chart_package}"

					placeholder_digest="sha256:0000000000000000000000000000000000000000000000000000000000000000"
					sample_digest="sha256:1111111111111111111111111111111111111111111111111111111111111111"
					sample_git_sha="1111111111111111111111111111111111111111"
					chart_render="$(mktemp)"
					gitops_values="$(mktemp).yaml"
					gitops_render="$(mktemp)"
					gitops_kustomize="$(mktemp)"
					modules_yaml="$(mktemp)"
					published_values="$(mktemp).yaml"
					published_render="$(mktemp)"
					telemetry_render="$(mktemp)"
					telemetry_empty_render="$(mktemp)"
					lineage_default_render="$(mktemp)"
					lineage_cluster_render="$(mktemp)"
					missing_uuid_stderr="$(mktemp)"
					malformed_uuid_stderr="$(mktemp)"
					malformed_action_stderr="$(mktemp)"
					lineage_uuid="123e4567-e89b-12d3-a456-426614174000"
					malformed_lineage_uuid="not-a-uuid"
					chart_secret_args=(
					  --set-string secret.sessionKey=ci-session-key
					  --set-string secret.occupantIdSecret=ci-occupant-id-secret-32-bytes-long
					)

					cue vet .
					cue vet . ../infrastructure/waddle.cloud/gitops/waddle-server/runtime-external-secret.yaml -d '#RuntimeExternalSecret'
					cue vet deployment.cue ../infrastructure/waddle.cloud/gitops/waddle-server/apns-external-secret.yaml -d '#ApnsExternalSecret'
					cue vet . ../infrastructure/waddle.cloud/gitops/waddle-server/spicedb-config-external-secret.yaml -d '#SpiceDbExternalSecret'
					for manifest in ../infrastructure/waddle.cloud/gitops/waddle-server/*external-secret.yaml; do
					  cue vet . "${manifest}" -d '#ExternalSecretNoDefaultPassword'
					done

					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false > /dev/null 2>&1; then
					  echo "chart must require an operator-owned WADDLE_SESSION_KEY and WADDLE_OCCUPANT_ID_SECRET source" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set secret.create=false \
					  "${chart_secret_args[@]}" > /dev/null 2>&1; then
					  echo "chart must reject inline runtime secrets when secret.create=false because no Secret is rendered" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string 'extraSecretRefs[0]=not-runtime-secrets' > /dev/null 2>&1; then
					  echo "chart must reject arbitrary extraSecretRefs as proof of required runtime keys" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  "${chart_secret_args[@]}" \
					  > "${lineage_default_render}" ; then
					  :
					else
					  echo "chart template must succeed with default lineage settings when clustering is off" >&2
					  exit 1
					fi
					if grep -q "WADDLE_DB_LINEAGE_ACTION" "${lineage_default_render}"; then
					  echo "WADDLE_DB_LINEAGE_ACTION must not render when deployment.lineageAction is unset" >&2
					  exit 1
					fi
					if grep -q 'WADDLE_DEPLOYMENT_UUID' "${lineage_default_render}"; then
					  echo "WADDLE_DEPLOYMENT_UUID must not render when deployment.uuid is unset (a present-but-empty env var fails server startup)" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set clustering.enabled=true \
					  --set database.driver=postgres \
					  --set deployment.uuid="${lineage_uuid}" \
					  --set deployment.lineageAction=enroll \
					  --set config.s3Endpoint=http://127.0.0.1 \
					  --set config.s3Bucket=placeholder-bucket \
					  --set-string secret.clusteringKeypairPool="one\\,two\\,three" \
					  "${chart_secret_args[@]}" \
					  > "${lineage_cluster_render}" ; then
					  :
					else
					  echo "clustered chart render must succeed with valid deployment.uuid" >&2
					  exit 1
					fi
					if ! grep -q "WADDLE_DEPLOYMENT_UUID: \"${lineage_uuid}\"" "${lineage_cluster_render}"; then
					  echo "WADDLE_DEPLOYMENT_UUID must render in clustered deployments with valid UUID" >&2
					  exit 1
					fi
					if ! grep -q 'WADDLE_DB_LINEAGE_ACTION: "enroll"' "${lineage_cluster_render}"; then
					  echo "WADDLE_DB_LINEAGE_ACTION must render when deployment.lineageAction is set" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set clustering.enabled=true \
					  --set database.driver=postgres \
					  --set config.s3Endpoint=http://127.0.0.1 \
					  --set config.s3Bucket=placeholder-bucket \
					  --set-string secret.clusteringKeypairPool="one\\,two\\,three" \
					  "${chart_secret_args[@]}" >/dev/null 2>"${missing_uuid_stderr}"; then
					  echo "chart template must fail clustering without deployment.uuid" >&2
					  exit 1
					fi
					if ! grep -q "clustering.enabled=true requires deployment.uuid to be set to a stable non-empty RFC-4122 UUID for lineage comparison." "${missing_uuid_stderr}"; then
					  echo "chart template must explain clustering's deployment.uuid requirement" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string deployment.uuid="${malformed_lineage_uuid}" \
					  "${chart_secret_args[@]}" >/dev/null 2>"${malformed_uuid_stderr}"; then
					  echo "chart template must fail malformed deployment.uuid" >&2
					  exit 1
					fi
					if ! grep -q "deployment.uuid must be a lower-case RFC-4122 UUID (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx) when set; remove/clear it or provide a valid value" "${malformed_uuid_stderr}"; then
					  echo "chart template must explain malformed deployment.uuid values" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string deployment.uuid="${lineage_uuid}" \
					  --set-string deployment.lineageAction=enrol \
					  "${chart_secret_args[@]}" >/dev/null 2>"${malformed_action_stderr}"; then
					  echo "chart template must fail a malformed deployment.lineageAction (a typo here crash-loops the fleet)" >&2
					  exit 1
					fi
					if ! grep -q 'deployment.lineageAction must be' "${malformed_action_stderr}"; then
					  echo "chart template must explain malformed deployment.lineageAction values" >&2
					  exit 1
					fi
					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string deployment.lineageAction=enroll \
					  "${chart_secret_args[@]}" >/dev/null 2>&1; then
					  echo "chart template must reject a lineage action without deployment.uuid (the server exits without one)" >&2
					  exit 1
					fi

					helm lint charts/waddle-server --set spicedb.enabled=false "${chart_secret_args[@]}"
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  "${chart_secret_args[@]}" > "${chart_render}"
					configmap_env_value() {
					  local render_file="$1"
					  local key="$2"
					  yq -r "select(.kind == \"ConfigMap\") | .data.${key} // \"\"" "${render_file}"
					}
					configmap_has_key() {
					  local render_file="$1"
					  local key="$2"
					  yq -e "select(.kind == \"ConfigMap\") | .data | has(\"${key}\")" "${render_file}" > /dev/null
					}
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string telemetry.otlpEndpoint=http://otel-sentinel:4317 \
					  --set-string telemetry.serviceName=sentinel-service-name \
					  --set-string telemetry.serviceVersion=sentinel-service-version \
					  --set-string telemetry.deploymentEnvironment=sentinel-deployment-environment \
					  --set-string telemetry.tracesSampler=parentbased_traceidratio \
					  --set telemetry.tracesSamplerArg=0 \
					  --set-string config.corsOrigins=https://sentinel.example \
					  --set-string config.gifProxyOrigin=https://gif.sentinel.example \
					  "${chart_secret_args[@]}" > "${telemetry_render}"
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  --set-string telemetry.otlpEndpoint= \
					  --set-string telemetry.serviceName= \
					  --set-string telemetry.serviceVersion= \
					  --set-string telemetry.deploymentEnvironment= \
					  --set-string telemetry.tracesSampler= \
					  --set-string telemetry.tracesSamplerArg= \
					  --set-string config.corsOrigins= \
					  --set-string config.gifProxyOrigin= \
					  "${chart_secret_args[@]}" > "${telemetry_empty_render}"

					if [ "$(configmap_env_value "${telemetry_render}" OTEL_EXPORTER_OTLP_ENDPOINT)" != "http://otel-sentinel:4317" ]; then
					  echo "telemetry.otlpEndpoint must render OTEL_EXPORTER_OTLP_ENDPOINT with the configured value" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" OTEL_SERVICE_NAME)" != "sentinel-service-name" ]; then
					  echo "telemetry.serviceName must render OTEL_SERVICE_NAME with the configured value" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" OTEL_SERVICE_VERSION)" != "sentinel-service-version" ]; then
					  echo "telemetry.serviceVersion must render OTEL_SERVICE_VERSION with the configured value" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" OTEL_RESOURCE_ATTRIBUTES)" != "deployment.environment=sentinel-deployment-environment" ]; then
					  echo "telemetry.deploymentEnvironment must render OTEL_RESOURCE_ATTRIBUTES=deployment.environment=<value>" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" OTEL_TRACES_SAMPLER)" != "parentbased_traceidratio" ]; then
					  echo "telemetry.tracesSampler must render OTEL_TRACES_SAMPLER with the configured value" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" OTEL_TRACES_SAMPLER_ARG)" != "0" ]; then
					  echo "telemetry.tracesSamplerArg must render OTEL_TRACES_SAMPLER_ARG even when the configured value is numeric 0" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" WADDLE_CORS_ORIGINS)" != "https://sentinel.example" ]; then
					  echo "config.corsOrigins must render WADDLE_CORS_ORIGINS with the configured value" >&2
					  exit 1
					fi
					if [ "$(configmap_env_value "${telemetry_render}" WADDLE_GIF_PROXY_ORIGIN)" != "https://gif.sentinel.example" ]; then
					  echo "config.gifProxyOrigin must render WADDLE_GIF_PROXY_ORIGIN with the configured value" >&2
					  exit 1
					fi

					for omitted_render in "${chart_render}" "${telemetry_empty_render}"; do
					  for omitted_key in OTEL_EXPORTER_OTLP_ENDPOINT OTEL_SERVICE_NAME OTEL_SERVICE_VERSION OTEL_RESOURCE_ATTRIBUTES OTEL_TRACES_SAMPLER OTEL_TRACES_SAMPLER_ARG WADDLE_CORS_ORIGINS WADDLE_GIF_PROXY_ORIGIN; do
					    if configmap_has_key "${omitted_render}" "${omitted_key}"; then
					      echo "${omitted_key} must be omitted entirely from the ConfigMap when its chart value is unset or empty" >&2
					      exit 1
					    fi
					  done
					done

					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  "${chart_secret_args[@]}" \
					  --set-string image.digest="${placeholder_digest}" > /dev/null 2>&1; then
					  echo "chart must reject the all-zero image digest placeholder" >&2
					  exit 1
					fi

					if helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set spicedb.enabled=false \
					  "${chart_secret_args[@]}" \
					  --set extensions.enabled=true \
					  --set-string 'extensions.modules[0].name=placeholder-extension' \
					  --set-string 'extensions.modules[0].registry=ghcr.io/waddle-social/waddle/extensions/placeholder-extension' \
					  --set-string "extensions.modules[0].digest=${placeholder_digest}" \
					  --set-string 'extensions.modules[0].namespace=urn:waddle:placeholder-extension:1' > /dev/null 2>&1; then
					  echo "chart must reject all-zero extension module digest placeholders" >&2
					  exit 1
					fi

					yq -o=yaml '.spec.values' ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > "${gitops_values}"
					yq -e '.spec.valuesFrom[] | select(.kind == "Secret" and .name == "waddle-apns-production" and .valuesKey == "WADDLE_APNS_SECRETS_CHECKSUM" and .targetPath == "apnsSecretChecksum" and .optional == false)' ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					if grep -R "${placeholder_digest}" ../infrastructure/waddle.cloud/gitops/waddle-server; then
					  echo "checked-in GitOps must not contain all-zero digest placeholders" >&2
					  exit 1
					fi
					if grep -R "github-enricher" ../infrastructure/waddle.cloud/gitops/waddle-server; then
					  echo "checked-in GitOps must not ship github-enricher" >&2
					  exit 1
					fi
					for forbidden in "helm.sh/hook" "secret-bootstrap" "bootstrap-secrets" "bitnami/kubectl"; do
					  if grep -R "${forbidden}" charts/waddle-server ../infrastructure/waddle.cloud/gitops/waddle-server; then
					    echo "chart/GitOps must not contain removed bootstrap hook token: ${forbidden}" >&2
					    exit 1
					  fi
					  if grep -q "${forbidden}" "${chart_render}"; then
					    echo "rendered chart must not contain removed bootstrap hook token: ${forbidden}" >&2
					    exit 1
					  fi
					done
					cue vet . "${gitops_values}" -d '#CheckedInGitOpsValues'
					helm lint charts/waddle-server \
					  --set-string deployment.uuid=018f47b2-4b2e-7a3a-9a4c-52a5a6a9c1c1 \
					  -f "${gitops_values}"
					# CI-only stand-in: prod is clustered, so chart 0.4.4 hard-requires
					# deployment.uuid — the REAL value must land in the infrastructure
					# repo's helmrelease values before this chart version rolls out
					# (see docs/operations/db-lineage.md). Without this stand-in the
					# render gate would be blocked on a change outside this repo.
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set-string deployment.uuid=018f47b2-4b2e-7a3a-9a4c-52a5a6a9c1c1 \
					  --set-string apnsSecretChecksum=ci-apns-secret-checksum \
					  -f "${gitops_values}" > "${gitops_render}"
					for env_name in WADDLE_SESSION_KEY WADDLE_OCCUPANT_ID_SECRET; do
					  yq -e "select(.kind == \"Deployment\") | .spec.template.spec.containers[] | select(.name == \"waddle-server\") | (.env // [])[] | select(.name == \"${env_name}\" and .valueFrom.secretKeyRef.name == \"waddle-runtime-secrets\" and .valueFrom.secretKeyRef.optional == false)" "${gitops_render}" > /dev/null
					done
					for apns_env in 'WADDLE_APNS_KEY_PATH|/var/run/secrets/waddle-apns/AuthKey.p8' 'WADDLE_APNS_TEAM_ID|6KXCJGJ45W' 'WADDLE_APNS_KEY_ID|CJR7U5CXHP' 'WADDLE_APNS_BUNDLE_ID|p4x.waddle.social'; do
					  env_name="${apns_env%%|*}"
					  env_value="${apns_env#*|}"
					  yq -e "select(.kind == \"Deployment\") | .spec.template.spec.containers[] | select(.name == \"waddle-server\") | (.env // [])[] | select(.name == \"${env_name}\" and .value == \"${env_value}\")" "${gitops_render}" > /dev/null
					done
					yq -e 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "apns-auth-key" and .secret.secretName == "waddle-apns-production" and .secret.defaultMode == 288 and .secret.items[0].key == "WADDLE_APNS_KEY_PEM" and .secret.items[0].path == "AuthKey.p8")' "${gitops_render}" > /dev/null
					yq -e 'select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "waddle-server") | .volumeMounts[] | select(.name == "apns-auth-key" and .mountPath == "/var/run/secrets/waddle-apns" and .readOnly == true)' "${gitops_render}" > /dev/null
					yq -e 'select(.kind == "Deployment") | .spec.template.metadata.annotations."checksum/apns-secret-value" == "ci-apns-secret-checksum"' "${gitops_render}" > /dev/null
					kubectl kustomize ../infrastructure/waddle.cloud/gitops/waddle-server > "${gitops_kustomize}"
					if grep -q "${placeholder_digest}" "${gitops_kustomize}"; then
					  echo "rendered GitOps must not contain all-zero digest placeholders" >&2
					  exit 1
					fi
					if grep -q "github-enricher" "${gitops_kustomize}"; then
					  echo "rendered GitOps must not contain github-enricher" >&2
					  exit 1
					fi
					for forbidden in "helm.sh/hook" "secret-bootstrap" "bootstrap-secrets" "bitnami/kubectl"; do
					  if grep -q "${forbidden}" "${gitops_render}" || grep -q "${forbidden}" "${gitops_kustomize}"; then
					    echo "rendered GitOps must not contain removed bootstrap hook token: ${forbidden}" >&2
					    exit 1
					  fi
					done

					jev_judgments_digest="$(python3 scripts/observer_release.py digest)"
					cue export . -e '#PublishedExtensionModules' --out json \
					  -t linkBoardDigest="${sample_digest}" \
					  -t aiChatbotDigest="${sample_digest}" \
					  -t decisionPollsDigest="${sample_digest}" \
					  -t githubDigest="${sample_digest}" \
					  -t jevJudgmentsDigest="${jev_judgments_digest}" > "${modules_yaml}"
					python3 scripts/observer_release.py validate < "${modules_yaml}"
					cp "${gitops_values}" "${published_values}"
					MODULES_YAML="${modules_yaml}" SAMPLE_DIGEST="${sample_digest}" SAMPLE_GIT_SHA="${sample_git_sha}" yq -i '
					  .image.digest = strenv(SAMPLE_DIGEST) |
					  .cutoverGuard = {"enabled": true, "allowedRevisions": [strenv(SAMPLE_GIT_SHA)]} |
					  .containerExtraEnv = ((.containerExtraEnv // []) | map(select(.name != "WADDLE_GIT_SHA"))) + [{"name": "WADDLE_GIT_SHA", "value": strenv(SAMPLE_GIT_SHA)}] |
					  .restrictedRuntime.releaseGitSha = strenv(SAMPLE_GIT_SHA) |
					  .extensions.enabled = true |
					  .extensions.modules = load(strenv(MODULES_YAML))
					' "${published_values}"
					cue vet . "${published_values}" -d '#PublishedValues' \
					  -t serverImageDigest="${sample_digest}" \
					  -t linkBoardDigest="${sample_digest}" \
					  -t aiChatbotDigest="${sample_digest}" \
					  -t decisionPollsDigest="${sample_digest}" \
					  -t githubDigest="${sample_digest}" \
					  -t jevJudgmentsDigest="${jev_judgments_digest}"
					helm lint charts/waddle-server \
					  --set-string deployment.uuid=018f47b2-4b2e-7a3a-9a4c-52a5a6a9c1c1 \
					  -f "${published_values}"
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set-string deployment.uuid=018f47b2-4b2e-7a3a-9a4c-52a5a6a9c1c1 \
					  -f "${published_values}" > "${published_render}"

					yq -e 'select(.kind == "ConfigMap") | .data.WADDLE_EXTENSIONS_JSON | from_json |
					  .modules[] | select(.name == "jev-judgments") |
					  (.config.provider == "openrouter" and
					  .config.deployment == "default" and
					  .config.model == "typesafe/jev-1.13" and
					  .config.credential_name == "default" and
					  (.capabilityGrants | sort | join(",")) == "message.observe,room.result.publish" and
					  .roomObservation.generation == 3 and
					  .roomObservation.scope.kind == "rooms" and
					  .roomObservation.max_concurrent == 8 and
					  .runtimeLimits.invocation_timeout_ms == 10000 and
					  .runtimeLimits.http_timeout_ms == 4000 and
					  .runtimeLimits.http_max_response_bytes == 65536 and
					  .runtimeLimits.http_max_requests == 1)' "${published_render}" > /dev/null
					if grep -q 'WADDLE_MESSAGE_JUDGMENT_OUTBOX_' "${published_render}"; then
					  echo "published configuration must use the Jev extension actor" >&2
					  exit 1
					fi

					rendered_image="$(yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "waddle-server") | .image' "${published_render}")"
					case "${rendered_image}" in
					  ghcr.io/waddle-social/waddle@sha256:1111111111111111111111111111111111111111111111111111111111111111) ;;
					  *) echo "published GitOps render must pin the server image by digest, got: ${rendered_image}" >&2; exit 1 ;;
					esac
					rendered_git_sha="$(yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "waddle-server") | (.env // [])[] | select(.name == "WADDLE_GIT_SHA") | .value' "${published_render}")"
					case "${rendered_git_sha}" in
					  "${sample_git_sha}") ;;
					  *) echo "published GitOps render must set WADDLE_GIT_SHA, got: ${rendered_git_sha:-<missing>}" >&2; exit 1 ;;
					esac
				"""#]
			inputs: list.Concat([_chartInputs, _gitopsWaddleServerInputs, _deploymentInputs, ["scripts/*cutover*.py", "scripts/*publish_chart.py", "scripts/test_chart_shutdown_budget.py", "scripts/*operator_rollout_gate.py", "crates/waddle-server/src/shutdown_deadline.rs"]])
		}

		buildContainerImage: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					if [ "$(uname -s)" != "Linux" ]; then
					  echo "waddle-server-image-stream is linux-only; run this with a Linux Nix builder or in CI." >&2
					  exit 1
					fi
					image_stream="$(nix build --print-out-paths ../#waddle-server-image-stream)"
					"${image_stream}" | docker image load
				"""#]
			inputs: _nixInputs
			dependsOn: [tasks.buildCi]
		}

		publishContainerImage: schema.#Task & {
			ci: github: permissions: packages: "write"
			// Reads sibling projects through module-file inputs and shells out to
			// cuenv, cue or nix, which need the host HOME. Hermetic tasks scrub
			// HOME, so run this in the live checkout with the ambient environment.
			hermetic: false
			command:  "bash"
			env: {
				CI_GITHUB_TOKEN: schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR: schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
				CI_GITHUB_REF_TYPE: schema.#EnvPassthrough & {name: "GITHUB_REF_TYPE"}
				CI_GITHUB_REF_NAME: schema.#EnvPassthrough & {name: "GITHUB_REF_NAME"}
				CUENV_ARCH: "amd64"
			}
			args: ["-c", #"""
					set -euo pipefail
					placeholder_digest="sha256:0000000000000000000000000000000000000000000000000000000000000000"
					GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
					GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"
					GITHUB_REF_TYPE="${CI_GITHUB_REF_TYPE:?missing GITHUB_REF_TYPE}"
					GITHUB_REF_NAME="${CI_GITHUB_REF_NAME:?missing GITHUB_REF_NAME}"
					case "${CUENV_ARCH}" in
					  amd64) ;;
					  *) echo "unsupported CUENV_ARCH=${CUENV_ARCH}" >&2; exit 1 ;;
					esac

					echo "${GITHUB_TOKEN}" | docker login ghcr.io --username "${GITHUB_ACTOR}" --password-stdin
					FULL_SHA="$(git rev-parse HEAD)"
					SHORT_SHA="$(git rev-parse --short HEAD)"
					mkdir -p ../target/digests

					# Resolve the same immutable outputs built by the parallel gates
					# from this checkout. FlakeHub supplies them across job runners.
					image_stream="$(nix build --print-out-paths --no-link ../#waddle-server-image-stream)"
					extension_bundle="$(nix build --print-out-paths --no-link ../#checks.x86_64-linux.waddle-server-extension-modules)"
					mkdir -p target/wasm32-wasip2/release
					for module in link_board ai_chatbot decision_polls github jev_judgments; do
					  test -s "${extension_bundle}/wasm/${module}.wasm"
					  install -m 0644 "${extension_bundle}/wasm/${module}.wasm" "target/wasm32-wasip2/release/${module}.wasm"
					done
					"${image_stream}" | docker image load

					docker tag ghcr.io/waddle-social/waddle:nix "ghcr.io/waddle-social/waddle:sha-${SHORT_SHA}"
					docker push "ghcr.io/waddle-social/waddle:sha-${SHORT_SHA}" 2>&1 | tee "../target/digests/push-${CUENV_ARCH}.log"
					digest="$(docker inspect --format='{{index .RepoDigests 0}}' "ghcr.io/waddle-social/waddle:sha-${SHORT_SHA}" | sed 's/^.*@//')"
					if [ -z "${digest}" ]; then
					  digest="$(grep -Eo 'sha256:[a-f0-9]{64}' "../target/digests/push-${CUENV_ARCH}.log" | tail -n1)"
					fi
					if [ -z "${digest}" ]; then
					  echo "No image digest found" >&2
					  exit 1
					fi
					if ! [[ "${digest}" =~ ^sha256:[a-f0-9]{64}$ ]]; then
					  echo "Invalid image digest: ${digest}" >&2
					  exit 1
					fi
					if [ "${digest}" = "${placeholder_digest}" ]; then
					  echo "Refusing to publish GitOps with the all-zero image digest placeholder" >&2
					  exit 1
					fi
					printf '%s\n' "${digest}" > "../target/digests/${CUENV_ARCH}.txt"

					TAG_ARGS=()
					TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:sha-${SHORT_SHA}")
					if [ "${GITHUB_REF_TYPE:-}" = "tag" ]; then
					  VERSION="${GITHUB_REF_NAME}"
					  TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:${VERSION}")
					  if [[ "${VERSION}" =~ ^v?([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
					    MAJOR="${BASH_REMATCH[1]}"
					    MINOR="${BASH_REMATCH[2]}"
					    PATCH="${BASH_REMATCH[3]}"
					    TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:${MAJOR}.${MINOR}.${PATCH}")
					    TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:${MAJOR}.${MINOR}")
					    TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:${MAJOR}")
					  fi
					else
					  TAG_ARGS+=("-t" "ghcr.io/waddle-social/waddle:main")
					fi

					docker buildx imagetools create "${TAG_ARGS[@]}" "ghcr.io/waddle-social/waddle@${digest}"
					docker buildx imagetools inspect "${TAG_ARGS[1]}"

					echo "${GITHUB_TOKEN}" | helm registry login ghcr.io --username "${GITHUB_ACTOR}" --password-stdin
					chart_package="$(helm package charts/waddle-server -d target/charts | awk '{print $NF}')"
					python3 scripts/publish_chart.py "${chart_package}"
					echo "${GITHUB_TOKEN}" | oras login ghcr.io -u "${GITHUB_ACTOR}" --password-stdin

					declare -a EXTENSIONS=(
					  "link-board:link_board:urn:waddle:link-board:1"
					  "ai-chatbot:ai_chatbot:urn:waddle:ai-chatbot:1"
					  "decision-polls:decision_polls:urn:waddle:decision-polls:1"
					  "github:github:urn:waddle:web-integration:1"
					)

					link_board_digest=""
					ai_chatbot_digest=""
					decision_polls_digest=""
					github_digest=""
					# Observer identity binds the exact released guest to its generation.
					# A host rebuild must not promote an incidental new observer binary.
					jev_judgments_digest="$(python3 scripts/observer_release.py digest)"
					python3 scripts/observer_release.py fetch > ../target/digests/jev-released.wasm
					modules_yaml="../target/digests/extensions-modules.json"
					for extension_spec in "${EXTENSIONS[@]}"; do
					  IFS=: read -r extension_name crate_name _namespace_scheme _namespace_rest <<< "${extension_spec}"
					  wasm_path="target/wasm32-wasip2/release/${crate_name}.wasm"
					  extension_ref="ghcr.io/waddle-social/waddle/extensions/${extension_name}:sha-${SHORT_SHA}"

					  test -s "${wasm_path}"
					  if [ "${extension_name}" = "ai-chatbot" ]; then
					    if grep -aE "AI provider unavailable|WADDLE_AI_PROVIDER|OPENROUTER_API_KEY|OPENAI_API_KEY" "${wasm_path}" >/dev/null; then
					      echo "Refusing to publish ai-chatbot WASM with legacy server-provider fallback strings" >&2
					      exit 1
					    fi
					  fi
					  oras push \
					    --artifact-type "application/vnd.waddle.extension.wasm.v1+wasm" \
					    "${extension_ref}" \
					    "${wasm_path}:application/wasm"
					  extension_digest="$(oras resolve "${extension_ref}")"
					  if ! [[ "${extension_digest}" =~ ^sha256:[a-f0-9]{64}$ ]]; then
					    echo "Invalid digest for ${extension_name}: ${extension_digest}" >&2
					    exit 1
					  fi
					  if [ "${extension_digest}" = "${placeholder_digest}" ]; then
					    echo "Refusing to pin all-zero digest placeholder for ${extension_name}" >&2
					    exit 1
					  fi
					  case "${extension_name}" in
					    link-board) link_board_digest="${extension_digest}" ;;
					    ai-chatbot) ai_chatbot_digest="${extension_digest}" ;;
					    decision-polls) decision_polls_digest="${extension_digest}" ;;
					    github) github_digest="${extension_digest}" ;;
					    *) echo "unknown extension ${extension_name}" >&2; exit 1 ;;
					  esac
					done
					cue export . -e '#PublishedExtensionModules' --out json \
					  -t linkBoardDigest="${link_board_digest:?missing link-board digest}" \
					  -t aiChatbotDigest="${ai_chatbot_digest:?missing ai-chatbot digest}" \
					  -t decisionPollsDigest="${decision_polls_digest:?missing decision-polls digest}" \
					  -t githubDigest="${github_digest:?missing github digest}" \
					  -t jevJudgmentsDigest="${jev_judgments_digest:?missing jev-judgments digest}" > "${modules_yaml}"
					python3 scripts/observer_release.py validate < "${modules_yaml}"

					# The complete source history identifies the last Recreate window,
					# even when its build was canceled before publishing any artifact.
					if [ "$(git rev-parse --is-shallow-repository)" = true ]; then
					  git fetch --unshallow origin
					fi
					cutover_revisions="$(mktemp)"
					python3 scripts/cutover_revisions.py > "${cutover_revisions}"
					CUTOVER_REVISIONS="${cutover_revisions}" yq -i '.spec.values.cutoverGuard = {"enabled": true, "allowedRevisions": load(strenv(CUTOVER_REVISIONS))}' ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml

					FULL_SHA="${FULL_SHA}" yq -i ".spec.values.image.tag = \"sha-${SHORT_SHA}\" | .spec.values.image.digest = \"${digest}\" | .spec.values.containerExtraEnv = ((.spec.values.containerExtraEnv // []) | map(select(.name != \"WADDLE_GIT_SHA\"))) + [{\"name\": \"WADDLE_GIT_SHA\", \"value\": strenv(FULL_SHA)}] | .spec.values.restrictedRuntime.releaseGitSha = strenv(FULL_SHA) | .spec.values.extensions.enabled = true" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml
					yq -e ".spec.values.image.tag == \"sha-${SHORT_SHA}\"" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					yq -e ".spec.values.image.digest == \"${digest}\"" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					yq -e ".spec.values.containerExtraEnv[] | select(.name == \"WADDLE_GIT_SHA\") | .value == \"${FULL_SHA}\"" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					# The restricted runtime's handoff is composed with the same SHA
					# the pod reports; the two are published together.
					yq -e ".spec.values.restrictedRuntime.releaseGitSha == \"${FULL_SHA}\"" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					yq -i ".spec.values.extensions.modules = load(\"${modules_yaml}\")" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml
					yq -e ".spec.values.extensions.enabled == true" ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > /dev/null
					if grep -R "${placeholder_digest}" ../infrastructure/waddle.cloud/gitops/waddle-server; then
					  echo "refusing to publish GitOps with all-zero digest placeholders" >&2
					  exit 1
					fi
					if grep -R "github-enricher" ../infrastructure/waddle.cloud/gitops/waddle-server; then
					  echo "refusing to publish GitOps with github-enricher" >&2
					  exit 1
					fi
					gitops_values="$(mktemp).yaml"
					gitops_render="$(mktemp)"
					yq -o=yaml '.spec.values' ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml > "${gitops_values}"
					# Chart >= 0.4.4 hard-requires deployment.uuid for the clustered
					# prod values (#1652). Refuse to PUBLISH until the infrastructure
					# repo's HelmRelease carries the real value: publishing without it
					# would leave Flux unable to render the chart, silently stalling
					# every rollout. See docs/operations/db-lineage.md.
					if ! yq -r '.spec.values.deployment.uuid // ""' ../infrastructure/waddle.cloud/gitops/waddle-server/helmrelease.yaml \
					  | grep -Eq '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'; then
					  echo "refusing to publish: infrastructure helmrelease.yaml must set deployment.uuid to a lower-case RFC-4122 UUID (see docs/operations/db-lineage.md)" >&2
					  exit 1
					fi
					cue vet . "${gitops_values}" -d '#PublishedValues' \
					  -t serverImageDigest="${digest}" \
					  -t linkBoardDigest="${link_board_digest}" \
					  -t aiChatbotDigest="${ai_chatbot_digest}" \
					  -t decisionPollsDigest="${decision_polls_digest}" \
					  -t githubDigest="${github_digest}" \
					  -t jevJudgmentsDigest="${jev_judgments_digest}"
					# CI-only stand-in: prod is clustered, so chart 0.4.4 hard-requires
					# deployment.uuid — the REAL value must land in the infrastructure
					# repo's helmrelease values before this chart version rolls out
					# (see docs/operations/db-lineage.md). Without this stand-in the
					# render gate would be blocked on a change outside this repo.
					helm template waddle-server charts/waddle-server \
					  --namespace waddle \
					  --set-string deployment.uuid=018f47b2-4b2e-7a3a-9a4c-52a5a6a9c1c1 \
					  -f "${gitops_values}" > "${gitops_render}"
					rendered_image="$(yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "waddle-server") | .image' "${gitops_render}")"
					case "${rendered_image}" in
					  ghcr.io/waddle-social/waddle@"${digest}") ;;
					  *) echo "published GitOps render must pin the server image digest ${digest}, got: ${rendered_image}" >&2; exit 1 ;;
					esac
					rendered_git_sha="$(yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "waddle-server") | (.env // [])[] | select(.name == "WADDLE_GIT_SHA") | .value' "${gitops_render}")"
					case "${rendered_git_sha}" in
					  "${FULL_SHA}") ;;
					  *) echo "published GitOps render must set WADDLE_GIT_SHA=${FULL_SHA}, got: ${rendered_git_sha:-<missing>}" >&2; exit 1 ;;
					esac
					flux push artifact oci://ghcr.io/waddle-social/waddle/gitops-waddle-server:latest \
					  --path=../infrastructure/waddle.cloud/gitops/waddle-server \
					  --source="$(git config --get remote.origin.url)" \
					  --revision="${SHORT_SHA}"
				"""#]
			inputs: list.Concat([_nixInputs, _chartInputs, _gitopsWaddleServerInputs, _deploymentInputs, ["scripts/cutover_revisions.py", "scripts/publish_chart.py"]])
			outputs: ["target/digests/**"]
			dependsOn: [
				tasks.fmt,
				// checkCiDrift, checkSwitchableAlternativeProgram,
				// checkAlertRules, checkXmppClientFfiBindings and
				// renderDeployment.
				tasks.mainChecks,
				tasks.mainClippy,
				tasks.mainTest,
				tasks.mainDoctest,
				tasks.mainBuildImageStream,
				tasks.mainBuildExtensionModules,
				// No image ships unless the helper contracts passed and the
				// Postgres + all-features lane ran every required cluster
				// test on this exact commit.
				tasks.nixTestLocal,
			]
		}

		// Roll waddle-next (the operator-managed WaddleServer) to the image
		// publishContainerImage just pushed. The digest ships as its own small
		// artifact that infra-waddle-next substitutes into the WaddleServer;
		// the rest of waddle-next stays in the bootstrap bundle. It publishes
		// only once the operator artifact contains every operator change in
		// this commit and has had time to roll. The legacy waddle.chat
		// release above does not depend on it. fmt is listed so the job runs
		// on the normal runner profile, not the builder.
		publishWaddleNextServerImage: schema.#Task & {
			ci: github: permissions: packages: "write"
			hermetic: false
			command:  "bash"
			env: {
				CI_GITHUB_TOKEN:    schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR:    schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
				CI_GITHUB_REF_TYPE: schema.#EnvPassthrough & {name: "GITHUB_REF_TYPE"}
				CI_GITHUB_REF_NAME: schema.#EnvPassthrough & {name: "GITHUB_REF_NAME"}
			}
			args: ["-c", #"""
					set -euo pipefail
					placeholder_digest="sha256:0000000000000000000000000000000000000000000000000000000000000000"
					GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
					GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"
					GITHUB_REF_TYPE="${CI_GITHUB_REF_TYPE:?missing GITHUB_REF_TYPE}"
					GITHUB_REF_NAME="${CI_GITHUB_REF_NAME:?missing GITHUB_REF_NAME}"
					if [ "${GITHUB_REF_TYPE}" != "branch" ] || [ "${GITHUB_REF_NAME}" != "main" ]; then
					  echo "waddle-next follows main; not publishing from ${GITHUB_REF_TYPE} ${GITHUB_REF_NAME}."
					  exit 0
					fi
					FULL_SHA="$(git rev-parse HEAD)"
					SHORT_SHA="$(git rev-parse --short HEAD)"
					echo "${GITHUB_TOKEN}" | oras login ghcr.io -u "${GITHUB_ACTOR}" --password-stdin

					# publishContainerImage tagged this commit's image sha-<short>
					# and main in one step; the workflow's concurrency group keeps
					# main there until this run ends.
					digest="$(oras resolve "ghcr.io/waddle-social/waddle:sha-${SHORT_SHA}")"
					main_digest="$(oras resolve ghcr.io/waddle-social/waddle:main)"
					if ! [[ "${digest}" =~ ^sha256:[a-f0-9]{64}$ ]] || [ "${digest}" = "${placeholder_digest}" ]; then
					  echo "Invalid server image digest: ${digest}" >&2
					  exit 1
					fi
					if [ "${digest}" != "${main_digest}" ]; then
					  echo "waddle:main is ${main_digest}, not this commit's ${digest}" >&2
					  exit 1
					fi

					python3 scripts/operator_rollout_gate.py \
					  --artifact ghcr.io/waddle-social/waddle/gitops-waddle-operator:latest \
					  -- \#(strings.Join(_operatorRolloutPaths, " "))

					stage="$(mktemp -d)"
					cp ../infrastructure/waddle.cloud/gitops/waddle-next-server-image/*.yaml "${stage}/"
					DIGEST="${digest}" FULL_SHA="${FULL_SHA}" yq -i '.data.WADDLE_NEXT_SERVER_IMAGE_DIGEST = strenv(DIGEST) | .data.WADDLE_NEXT_SERVER_GIT_SHA = strenv(FULL_SHA)' "${stage}/configmap.yaml"
					render="$(mktemp)"
					kubectl kustomize "${stage}" > "${render}"
					yq -e "select(.kind == \"ConfigMap\" and .metadata.name == \"waddle-next-server-image\" and .metadata.namespace == \"flux-system\") | .data.WADDLE_NEXT_SERVER_IMAGE_DIGEST == \"${digest}\" and .data.WADDLE_NEXT_SERVER_GIT_SHA == \"${FULL_SHA}\"" "${render}" > /dev/null
					if grep -q "${placeholder_digest}" "${render}"; then
					  echo "refusing to publish the all-zero digest placeholder" >&2
					  exit 1
					fi

					flux push artifact oci://ghcr.io/waddle-social/waddle/gitops-waddle-next-server-image:latest \
					  --path="${stage}" \
					  --source="$(git config --get remote.origin.url)" \
					  --revision="main@sha1:${FULL_SHA}"
				"""#]
			inputs: [
				"scripts/operator_rollout_gate.py",
				schema.#ModuleFiles & {paths: [
					"infrastructure/waddle.cloud/gitops/waddle-next-server-image/**",
				]},
			]
			dependsOn: [tasks.fmt, tasks.publishContainerImage]
		}

		build: schema.#Task & {
			command: "cargo"
			args: ["build", "--bin", "waddle-server"]
			inputs: _cargoResolutionInputs
		}

		dev: schema.#Task & {
			command: "cargo"
			args: [
				"run",
				"--bin",
				"waddle-server",
			]
			dependsOn: [tasks.build]
		}

		reconcileServerWithSource: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					flux reconcile source oci waddle-server -n flux-system
					flux reconcile kustomization infra-waddle-server -n flux-system --with-source
					flux reconcile helmrelease waddle-server -n waddle --with-source
				"""#]
		}

		// XMPP compliance tasks — run as the xmppCompliance pipeline
		nixXmppUnitTests: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-xmpp-unit-tests"]
			// Preserve the former combined compliance workflow's triggers.
			inputs: list.Concat([_nixInputs, _chartInputs])
		}

		nixXmppServerTests: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-xmpp-server-tests"]
			inputs: list.Concat([_nixInputs, _chartInputs])
		}

		nixXmppXepIntegration: schema.#Task & {
			hermetic: false
			command:  "nix"
			args: ["build", "--print-build-logs", "../#checks.x86_64-linux.waddle-server-xmpp-xep-integration"]
			inputs: list.Concat([_nixInputs, _chartInputs])
		}

		xmppUnitTests: _nextestTask & {
			args: ["nextest", "run", "--package", "waddle-xmpp", "--lib", "--profile", "ci"]
		}

		xmppServerTests: _nextestTask & {
			args: ["nextest", "run", "--package", "waddle-server", "--profile", "ci"]
		}

		xmppXepIntegration: _nextestTask & {
			args: ["nextest", "run", "--package", "waddle-xmpp", "--tests", "--profile", "ci"]
		}

	}

	env: {
		CARGO_TERM_COLOR: "always"
		RUST_BACKTRACE:   "1"
		environment: test: {
			WADDLE_CERTS_EPHEMERAL:             "true"
			WADDLE_TEST_FIXED_ACCOUNT_ENABLED:  "true"
			WADDLE_TEST_FIXED_ACCOUNT_PASSWORD: "cuenv-test-password"
			WADDLE_UPLOAD_DIR:                  "./uploads"
			WADDLE_SESSION_KEY:                 "cuenv-test-session-key"
			// XEP-0421 occupant-id HMAC key. Test/CI value only — production
			// must set its own via the Helm chart or secret manager.
			WADDLE_OCCUPANT_ID_SECRET: "cuenv-test-occupant-id-secret-32-bytes-long"
		}
	}

}

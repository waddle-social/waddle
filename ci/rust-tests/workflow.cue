package rusttests

import (
	"list"
	"strings"
	wc "github.com/waddle-social/waddle/ci/contributors"
	server "github.com/waddle-social/waddle/server:cuenv"
)

// cuenv 0.55 wraps matrix jobs in the complete development shell and cannot
// disable artifact compression. Keep the task commands and cache setup in their
// existing CUE definitions while generating this focused workflow directly.
let _testTask = server.tasks.nixTestShards

// Client releases share the repository. Only server tags qualify PostgreSQL.
let _serverReleaseOrDispatch = "github.event_name == 'workflow_dispatch' || startsWith(github.ref, 'refs/tags/waddle-server-v')"

let _setupSteps = [
	{
		name: "Checkout"
		uses: "actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5"
		with: {
			"fetch-depth": 0
			ref: "${{ github.sha }}"
		}
	},
	for contributor in [wc.#Nix, wc.#FlakeHubCache, wc.#Hestia]
	for task in contributor.tasks {
		name: task.label
		uses: task.provider.github.uses
		with: task.provider.github.with
	},
]

workflow: {
	name: "waddle-server-rustTests"
	// A published GitHub release checks the tagged revision. Dispatch is
	// also available to qualify a candidate before publishing it.
	on: {
		release: types: ["published"]
		workflow_dispatch: {}
	}
	concurrency: {
		group:                "${{ github.workflow }}-${{ github.head_ref || github.ref }}"
		"cancel-in-progress": true
	}
	permissions: {}
	jobs: {
		"nixTest-builder": {
			name: "nixTest (compile and four isolated shards)"
			if: "${{ \(_serverReleaseOrDispatch) }}"
			// Namespace documents privileged runner containers for Nix mount
			// and user namespaces. Each job still has its own ephemeral VM.
			"runs-on": [
				"nscloud-ubuntu-24.04-amd64-32x64-with-features",
				"namespace-features:container.privileged=true;job.priority=1",
			]
			"timeout-minutes": 60
			permissions: {contents: "read", "id-token": "write"}
			steps: list.Concat([_setupSteps, [
				{
					name:  "Validate CI helper contracts"
					shell: "bash"
					run:   "bash server/scripts/check-ci-helper-contracts.sh"
				},
				{
					name:  "Compile and run four isolated test shards"
					shell: "bash"
					run: strings.Join(list.Concat([[_testTask.command], _testTask.args]), " ")
					"working-directory": "server"
				},
				{
					name: "Upload compiler and coverage diagnostics"
					if:   "${{ !cancelled() }}"
					uses: "actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a"
					with: {
						name:                   "nixTestArchive-diagnostics"
						path:                   "server/.ci/nextest-archive"
						"if-no-files-found":    "error"
						"include-hidden-files": true
					}
				},
			]])
		}
		"xmpp-postgres": {
			name: "Server XMPP (standalone PostgreSQL)"
			if: "${{ \(_serverReleaseOrDispatch) }}"
			"runs-on": [
				"nscloud-ubuntu-24.04-amd64-32x64-with-features",
				"namespace-features:container.privileged=true",
			]
			"timeout-minutes": 60
			permissions: {contents: "read", "id-token": "write"}
			steps: list.Concat([_setupSteps, [{
				name: "Run default-feature server XMPP tests with PostgreSQL"
				shell: "bash"
				run: "nix build --no-link --print-build-logs .#checks.x86_64-linux.waddle-server-xmpp-server-tests"
			}]])
		}
		nixTest: {
			name:              "nixTest"
			"runs-on":         "ubuntu-24.04"
			"timeout-minutes": 5
			if:                "${{ always() && (\(_serverReleaseOrDispatch)) }}"
			needs: ["nixTest-builder", "xmpp-postgres"]
			steps: [{
				name:  "Require the clustered and standalone PostgreSQL suites"
				shell: "bash"
				env: {
					SHARD_RESULT: "${{ needs['nixTest-builder'].result }}"
					XMPP_RESULT: "${{ needs['xmpp-postgres'].result }}"
				}
				run: #"""
					set -euo pipefail
					if [[ "$SHARD_RESULT" != success || "$XMPP_RESULT" != success ]]; then
					  echo "PostgreSQL results: shards=${SHARD_RESULT:-missing}, standalone=${XMPP_RESULT:-missing}" >&2
					  exit 1
					fi
					echo "All four test shards, inventory checks, and standalone PostgreSQL tests passed."
					"""#
			}]
		}
	}
}

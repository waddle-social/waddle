package cuenv

import (
	"encoding/json"
	"github.com/cuenv/cuenv/schema"
)

let policy = {
	// "PR smoke" runs on PRs and merge groups. "integration" aggregates the
	// combined-candidate lanes on merge groups; a pass-through job with the same
	// name satisfies it on the PR itself (waddle-integration-pr.yml).
	required_status_checks: [
		{context: "PR smoke", integration_id: 15368},
		{context: "integration", integration_id: 15368},
	]
	merge_queue: {
		merge_method:                      "SQUASH"
		grouping_strategy:                 "HEADGREEN"
		max_entries_to_build:              1
		min_entries_to_merge:              100
		max_entries_to_merge:              100
		min_entries_to_merge_wait_minutes: 30
		check_response_timeout_minutes:    180
	}
}

schema.#Project & {
	name: "waddle-github"
	runtime: flake: "../.."

	for operation in ["plan", "check", "apply"] {
		tasks: (operation): schema.#Task & {
			command:  "python3"
			args:     ["merge_queue.py", operation, json.Marshal(policy)]
			hermetic: false // Use the operator's authenticated gh session and read GitHub on every run.
		}
	}
}

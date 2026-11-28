package cuenv

import (
	"github.com/cuenv/cuenv/schema"
	xNix "github.com/cuenv/cuenv/contrib/nix"
	wc "github.com/waddle-social/waddle/ci/contributors"
)

schema.#Base...

config: ci: cuenv: {
	source:  "release"
	version: wc.#CuenvVersion
}

runtime: type: "nix"

// The shell hook and cuenv task runtime must select the same development shell.
if runtime.output == _|_ {
	hooks: onEnter: nix: xNix.#NixFlake
}
if runtime.output != _|_ {
	hooks: onEnter: nix: schema.#ExecHook & {
		order:     10
		propagate: false
		command:   "nix"
		args: ["print-dev-env", "\(runtime.flake)#\(runtime.output)"]
		source: true
		inputs: ["\(runtime.flake)/flake.nix", "\(runtime.flake)/flake.lock"]
	}
}

formatters: rust: {
	edition: "2021"
	includes: [
		"server/**/*.rs",
	]
}

vcs: {
	xeps: {
		url:       "https://github.com/xsf/xeps.git"
		reference: "master"
		vendor:    false
		path:      "xeps"
	}

	"cuenv-skills": {
		url:       "https://github.com/cuenv/cuenv.git"
		reference: "main"
		vendor:    false
		subdir:    ".agents/skills"
		path:      ".agents/skills"
	}
}

env: {
	environment: production: {
		CLOUDFLARE_ACCOUNT_ID: schema.#OnePasswordRef & {
			ref: "op://waddle-production/Cloudflare/username"
		}
		CLOUDFLARE_API_TOKEN: schema.#OnePasswordRef & {
			ref: "op://waddle-production/Cloudflare/password"
		}

		// Public Grafana Cloud Faro collector for waddle.chat RUM. These are
		// runtime Worker vars, passed by the chat `deploy` task with
		// `wrangler deploy --var`, never baked into the build: the published
		// build is also deployed for other tenants (rawkode.chat), which set
		// their own or none. Scoped to production so previews, PR, and local
		// deployments ship telemetry off.
		FARO_URL:         "https://faro-collector-prod-eu-west-6.grafana.net/collect/0eab89b00ec9f7cfd5c97e96636a3d20"
		FARO_APP_NAME:    "waddle-chat"
		FARO_ENVIRONMENT: "production"

		FARO_SOURCEMAP_ENDPOINT: "https://faro-api-prod-eu-west-6.grafana.net/faro/api/v1"
		FARO_SOURCEMAP_APP_ID:   "92"
		FARO_SOURCEMAP_APP_NAME: "waddle-chat"
		FARO_SOURCEMAP_ENABLED:  "true"
		FARO_SOURCEMAP_STACK_ID: "1602000"
		FARO_SOURCEMAP_API_KEY: schema.#OnePasswordRef & {
			ref: "op://waddle-production/Grafana-Faro/source-maps"
		}
	}
}

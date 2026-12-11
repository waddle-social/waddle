package cuenv

import (
	"github.com/cuenv/cuenv/schema"
	wc "github.com/waddle-social/waddle/ci/contributors"
)

schema.#Project & {
	name: "waddle-cloud"

	runtime: {
		type:  "nix"
		flake: "../.."
	}

	let _t = tasks

	cache: remote: wc.#NamespaceRemoteCache

	ci: providers: ["github"]
	ci: contributors: [wc.#Nix, wc.#Hestia, wc.#NamespaceBazelCache, wc.#CuenvRelease, wc.#Infisical, wc.#InfisicalOidc]

	// Grafana Cloud ruler credentials for rulesSync (#1324). Resolved
	// from Infisical project waddle-ci, folder /grafana-cloud, on main-push CI (the Infisical
	// contributors + pipeline environment), mirroring chat's Cloudflare/Faro
	// pattern. See rules/README.md.
	// cuenv resolves an environment secret for every task that runs unless a
	// policy withholds it, so without these each pipeline task read all seven
	// from Infisical and the burst hit its rate limit (HTTP 429).
	let _rulesSyncOnly = [{allowTasks: ["rulesSync"]}]
	let _dashboardTasksOnly = [{allowTasks: ["dashboardsSync", "deployAnnotation"]}]
	env: {
		environment: production: {
			GRAFANA_CLOUD_MIMIR_ADDRESS: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "MIMIR_ADDRESS"}, policies: _rulesSyncOnly}
			GRAFANA_CLOUD_MIMIR_TENANT_ID: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "MIMIR_TENANT_ID"}, policies: _rulesSyncOnly}
			GRAFANA_CLOUD_LOKI_ADDRESS: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "LOKI_ADDRESS"}, policies: _rulesSyncOnly}
			GRAFANA_CLOUD_LOKI_TENANT_ID: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "LOKI_TENANT_ID"}, policies: _rulesSyncOnly}
			GRAFANA_CLOUD_RULER_TOKEN: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "RULER_TOKEN"}, policies: _rulesSyncOnly}
			GRAFANA_CLOUD_URL: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "URL"}, policies: _dashboardTasksOnly}
			GRAFANA_CLOUD_DASHBOARDS_TOKEN: {value: wc.#InfisicalSecret & {secretPath: "/grafana-cloud", secretName: "DASHBOARDS_TOKEN"}, policies: _dashboardTasksOnly}
		}
	}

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
			derivePaths: true
			environment: "production"
			when: {
				branch: ["main"]
				defaultBranch: true
				manual:        true
			}
			provider: github: permissions: {
				packages:   "write"
				"id-token": "write"
			}
			tasks: [_t.helmPush, _t.gitopsRender, _t.gitopsPush, _t.deployAnnotation, _t.rulesLint, _t.rulesTest, _t.rulesSync, _t.dashboardsSync]
		}
		pullRequest: {
			derivePaths: true
			when: manual: true
			provider: github: runner: "ubuntu-24.04"
			provider: github: permissions: {
				"id-token":      "write"
				contents:        "read"
				checks:          "write"
				"pull-requests": "write"
			}
			tasks: [_t.gitopsRender, _t.rulesLint, _t.rulesTest, _t.dashboardsLint]
		}
	}

	tasks: {
		helmPush: schema.#Task & {
			ci: github: permissions: packages: "write"
			command: "bash"
			env: {
				CI_GITHUB_TOKEN: schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR: schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
			}
			args: ["-c", #"""
					set -euo pipefail
					GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
					GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"
					echo "${GITHUB_TOKEN}" | helm registry login ghcr.io --username "${GITHUB_ACTOR}" --password-stdin
					helm lint charts/livekit-sfu \
					  --set apiKeys.existingSecret=livekit-sfu-api-keys \
					  --set signaling.host=sfu.waddle.social \
					  --set signaling.tlsSecretName=sfu-waddle-social-tls \
					  --set webhook.enabled=true \
					  --set webhook.apiKey=ci-key \
					  --set 'webhook.urls={http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook}' \
					  --set turn.secretName=turn-waddle-social-tls \
					  --set livekit.turn.enabled=true \
					  --set livekit.turn.domain=turn.waddle.social \
					  --set livekit.rtc.tcp_port=30881 \
					  --set livekit.rtc.udp_port=30882 \
					  --set livekit.turn.udp_port=30478 \
					  --set livekit.turn.relay_range_start=30000 \
					  --set livekit.turn.relay_range_end=40000 \
					  --set nodePorts.rtc.tcp=30881 \
					  --set nodePorts.rtc.udp=30882 \
					  --set nodePorts.turnUdp.enabled=true \
					  --set nodePorts.turnUdp.udp=30478
					helm package charts/livekit-sfu -d /tmp/charts
					chart_version="$(helm show chart charts/livekit-sfu | awk '$1 == "version:" { print $2 }')"
					if helm show chart oci://ghcr.io/waddle-social/waddle/charts/livekit-sfu --version "${chart_version}" >/dev/null 2>&1; then
					  echo "LiveKit chart ${chart_version} already exists, skipping."
					else
					  helm push /tmp/charts/livekit-sfu-*.tgz oci://ghcr.io/waddle-social/waddle/charts
					fi
				"""#]
			inputs: ["charts/livekit-sfu/**", "env.cue"]
		}
		// Render the bootstrap bundle and the directories that the operator
		// and server pipelines publish. waddle-next is rendered the way Flux
		// applies it: substituted from the waddle-next-server-image ConfigMap,
		// failing on any variable that ConfigMap does not provide.
		gitopsRender: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					sample_digest="sha256:1111111111111111111111111111111111111111111111111111111111111111"
					sample_git_sha="1111111111111111111111111111111111111111"
					sample_ai_digest="sha256:2222222222222222222222222222222222222222222222222222222222222222"
					sample_jev_digest="sha256:3333333333333333333333333333333333333333333333333333333333333333"
					sample_github_digest="sha256:4444444444444444444444444444444444444444444444444444444444444444"
					python3 -m unittest discover -s scripts -p 'test_check_published_substitutions.py'
					kubectl kustomize gitops > /dev/null
					kubectl kustomize gitops/waddle-operator > /dev/null
					image_config="$(mktemp)"
					next_render="$(mktemp)"
					kubectl kustomize gitops/waddle-next-server-image > "${image_config}"
					# Each check extracts a value and compares it in the shell, so a
					# failure names what differed instead of yq's bare "no matches".
					expect() {
					  if [ "$2" != "$3" ]; then
					    echo "gitopsRender: $1 is '$2', expected '$3'" >&2
					    exit 1
					  fi
					}
					image_keys="$(yq 'select(.kind == "ConfigMap" and .metadata.name == "waddle-next-server-image" and .metadata.namespace == "flux-system") | .data | keys | sort | join(",")' "${image_config}")"
					expect "the waddle-next-server-image ConfigMap keys" "${image_keys}" "WADDLE_NEXT_EXT_AI_CHATBOT_DIGEST,WADDLE_NEXT_EXT_GITHUB_DIGEST,WADDLE_NEXT_EXT_JEV_JUDGMENTS_DIGEST,WADDLE_NEXT_SERVER_GIT_SHA,WADDLE_NEXT_SERVER_IMAGE_DIGEST"
					kubectl kustomize gitops/waddle-next \
					  | env -i PATH="${PATH}" WADDLE_NEXT_SERVER_IMAGE_DIGEST="${sample_digest}" WADDLE_NEXT_SERVER_GIT_SHA="${sample_git_sha}" WADDLE_NEXT_EXT_AI_CHATBOT_DIGEST="${sample_ai_digest}" WADDLE_NEXT_EXT_GITHUB_DIGEST="${sample_github_digest}" WADDLE_NEXT_EXT_JEV_JUDGMENTS_DIGEST="${sample_jev_digest}" flux envsubst --strict \
					  > "${next_render}"
					server='select(.kind == "WaddleServer" and .metadata.name == "waddle")'
					expect "the WaddleServer image digest" "$(yq "${server} | .spec.image.digest" "${next_render}")" "${sample_digest}"
					expect "the ai-chatbot module digest" "$(yq "${server} | .spec.extensions.modules[] | select(.name == \"ai-chatbot\") | .digest" "${next_render}")" "${sample_ai_digest}"
					expect "the github module digest" "$(yq "${server} | .spec.extensions.modules[] | select(.name == \"github\") | .digest" "${next_render}")" "${sample_github_digest}"
					expect "the jev-judgments module digest" "$(yq "${server} | .spec.extensions.modules[] | select(.name == \"jev-judgments\") | .digest" "${next_render}")" "${sample_jev_digest}"
					echo "GitOps directories render."
				"""#]
			inputs: ["gitops/**", "scripts/check_published_substitutions.py", "scripts/test_check_published_substitutions.py", "env.cue"]
		}
		gitopsPush: schema.#Task & {
			dependsOn: [gitopsRender]
			ci: github: permissions: packages: "write"
			command: "bash"
			env: {
				CI_GITHUB_TOKEN: schema.#EnvPassthrough & {name: "GITHUB_TOKEN"}
				CI_GITHUB_ACTOR: schema.#EnvPassthrough & {name: "GITHUB_ACTOR"}
			}
			args: ["-c", #"""
					set -euo pipefail
					GITHUB_TOKEN="${CI_GITHUB_TOKEN:?missing GITHUB_TOKEN}"
					GITHUB_ACTOR="${CI_GITHUB_ACTOR:?missing GITHUB_ACTOR}"
					echo "${GITHUB_TOKEN}" | oras login ghcr.io -u "${GITHUB_ACTOR}" --password-stdin

					# Gate: infra-waddle-next substitutes ${WADDLE_NEXT_*} from the
					# ConfigMap the server pipeline publishes. Refuse to publish a
					# bundle that needs a key that ConfigMap does not carry yet, since
					# it would substitute empty and block the whole kustomization.
					published="$(mktemp -d)"
					if ! flux pull artifact oci://ghcr.io/waddle-social/waddle/gitops-waddle-next-server-image:latest -o "${published}"; then
					  echo "gitopsPush: cannot pull oci://ghcr.io/waddle-social/waddle/gitops-waddle-next-server-image:latest." >&2
					  echo "It may not exist yet (fresh environment) or be unreachable. Run waddle-server-default (publishWaddleNextServerImage) to publish it, then re-run this cloud job." >&2
					  exit 1
					fi
					python3 scripts/check_published_substitutions.py gitops/waddle-next "${published}"

					flux push artifact oci://ghcr.io/waddle-social/waddle/gitops:latest \
					  --path=./gitops \
					  --source="$(git config --get remote.origin.url)" \
					  --revision="$(git rev-parse --short HEAD)"

					flux push artifact oci://ghcr.io/waddle-social/waddle/gitops-livekit-sfu:latest \
					  --path=./gitops/livekit-sfu \
					  --source="$(git config --get remote.origin.url)" \
					  --revision="$(git rev-parse --short HEAD)"
				"""#]
			inputs: ["gitops/**", "scripts/check_published_substitutions.py", "env.cue"]
		}
		// Record the GitOps artifact push as a Grafana organization
		// annotation. Flux reconciliation is asynchronous, so this marks the
		// rollout handoff rather than claiming the pods are already ready.
		// Sequenced after both pushes so a failed push never gets a marker.
		// The annotation is best-effort telemetry: transient errors
		// (408/429/5xx, e.g. a cold-starting Cloud instance, plus
		// retryable curl transport failures) are retried briefly and then
		// tolerated with a run-level warning. Misconfiguration — other
		// 4xx responses, DNS failures, malformed URLs, cert verification
		// errors — still fails the task (TLS handshake drops, curl 35,
		// are retried since they are usually mid-handshake network
		// failures). A hard deadline caps total retry wall time so the
		// job cannot linger inside the workflow's cancel-in-progress
		// window. Retrying the POST can duplicate markers — classically
		// when --max-time aborts client-side after Grafana already
		// committed the annotation; acceptable for telemetry.
		deployAnnotation: schema.#Task & {
			dependsOn: [helmPush, gitopsPush]
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					: "${GRAFANA_CLOUD_URL:?missing Infisical waddle-ci /grafana-cloud/URL (see dashboards/README.md)}"
					: "${GRAFANA_CLOUD_DASHBOARDS_TOKEN:?missing Infisical waddle-ci /grafana-cloud/DASHBOARDS_TOKEN}"
					grafana_url="${GRAFANA_CLOUD_URL%/}"
					revision="$(git rev-parse --short HEAD)"
					timestamp_ms="$(( $(date +%s) * 1000 ))"
					annotation_response="$(mktemp)"
					trap 'rm -f "${annotation_response}"' EXIT
					annotation_payload="$(jq -n \
					  --arg text "waddle infra deploy ${revision}" \
					  --argjson time "${timestamp_ms}" \
					  '{text: $text, tags: ["deploy", "waddle"], time: $time}')"
					retry_deadline="$(( SECONDS + 45 ))"
					for attempt in 1 2 3 4 5; do
					  remaining="$(( retry_deadline - SECONDS ))"
					  if [ "${remaining}" -le 0 ]; then
					    break
					  fi
					  max_time=15
					  if [ "${remaining}" -lt "${max_time}" ]; then
					    max_time="${remaining}"
					  fi
					  : > "${annotation_response}"
					  curl_rc=0
					  annotation_status="$(curl -sS --connect-timeout 5 --max-time "${max_time}" \
					      -o "${annotation_response}" -w '%{http_code}' \
					      -X POST "${grafana_url}/api/annotations" \
					      -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}" \
					      -H 'Content-Type: application/json' \
					      --data-binary "${annotation_payload}")" || curl_rc=$?
					  if [ "${curl_rc}" -ne 0 ]; then
					    case "${curl_rc}" in
					      7 | 16 | 18 | 28 | 35 | 52 | 55 | 56 | 92)
					        echo "Grafana annotation attempt ${attempt} hit transient curl error ${curl_rc}." >&2
					        ;;
					      *)
					        echo "Grafana annotation request failed with curl exit ${curl_rc}; check GRAFANA_CLOUD_URL." >&2
					        exit 1
					        ;;
					    esac
					  else
					    case "${annotation_status}" in
					      2??)
					        echo "Grafana deploy annotation posted for ${revision}."
					        exit 0
					        ;;
					      408 | 429 | 5??)
					        echo "Grafana annotation attempt ${attempt} got HTTP ${annotation_status}:" >&2
					        cat "${annotation_response}" >&2
					        ;;
					      *)
					        echo "Grafana annotation creation failed with HTTP ${annotation_status}:" >&2
					        cat "${annotation_response}" >&2
					        exit 1
					        ;;
					    esac
					  fi
					  if [ "${attempt}" -ge 5 ]; then
					    break
					  fi
					  backoff="$(( 1 << attempt ))"
					  remaining="$(( retry_deadline - SECONDS ))"
					  if [ "${remaining}" -le 0 ]; then
					    break
					  fi
					  if [ "${backoff}" -gt "${remaining}" ]; then
					    backoff="${remaining}"
					  fi
					  sleep "${backoff}"
					done
					echo "::warning title=Grafana deploy annotation skipped::Grafana unavailable after ${attempt} attempts; no deploy marker for ${revision}."
					exit 0
				"""#]
			inputs: ["gitops/**", "charts/**", "env.cue"]
		}
		// Lint every alert-rule file (alerts-as-code, #1324). Runs on
		// every PR touching rules/** so a broken rule fails the PR,
		// not the pager.
		rulesLint: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					mimirtool rules lint rules/mimir/*.yaml
					lokitool rules lint --rule-files "$(ls rules/loki/*.yaml | paste -sd, -)"
					echo "All alert rule files lint clean."
				"""#]
			cache: mode: "read-write"
			hermetic: sandbox: "auto"
			inputs: ["rules/**", "env.cue"]
		}
		// Behavioural alert evidence (#2046 W1.12): promtool checks and
		// unit tests for every Mimir rule file, then the real-translator
		// OTLP contract over the Rust-pinned name fixtures under server/.
		// Gates rulesSync on main. It reads those fixtures from the live
		// checkout, so it is not hermetic. Inputs are project-local on
		// purpose: this pipeline is not expanded, and `cuenv ci` selects
		// tasks by matching repo-relative changed paths against inputs
		// without resolving ../, so ../ inputs here would never select it.
		// Fixture, unit and flake changes are covered by server's
		// checkAlertRules, which gates the image publish.
		rulesTest: schema.#Task & {
			hermetic: false
			command:  "bash"
			args: ["-c", #"""
					set -euo pipefail
					prometheus_bin="$(command -v prometheus)"
					PROMETHEUS_BIN="${prometheus_bin}" sh rules/tests/run.sh
					echo "Alert rule tests and OTLP name contract pass."
				"""#]
			inputs: ["rules/**", "env.cue"]
		}
		// Validate every dashboard document on PRs. The skeleton exemption is
		// declared in the dashboard's own tags rather than hidden in CI logic.
		dashboardsLint: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					./scripts/validate-dashboards.sh
				"""#]
			cache: mode: "read-write"
			hermetic: sandbox: "auto"
			inputs: ["dashboards/**", "scripts/validate-dashboards.sh", "env.cue"]
		}
		// Sync the rule trees to the Grafana Cloud rulers (main push
		// only). Sync is authoritative within the `waddle` namespace;
		// see rules/README.md for the required secrets. Never publishes
		// rules that fail lint or their promtool/contract tests.
		rulesSync: schema.#Task & {
			dependsOn: [rulesLint, rulesTest]
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					: "${GRAFANA_CLOUD_MIMIR_ADDRESS:?missing Infisical waddle-ci /grafana-cloud/MIMIR_ADDRESS (see rules/README.md)}"
					: "${GRAFANA_CLOUD_MIMIR_TENANT_ID:?missing Infisical waddle-ci /grafana-cloud/MIMIR_TENANT_ID}"
					: "${GRAFANA_CLOUD_LOKI_ADDRESS:?missing Infisical waddle-ci /grafana-cloud/LOKI_ADDRESS}"
					: "${GRAFANA_CLOUD_LOKI_TENANT_ID:?missing Infisical waddle-ci /grafana-cloud/LOKI_TENANT_ID}"
					: "${GRAFANA_CLOUD_RULER_TOKEN:?missing Infisical waddle-ci /grafana-cloud/RULER_TOKEN}"
					mimirtool rules sync \
					  --address="${GRAFANA_CLOUD_MIMIR_ADDRESS}" \
					  --id="${GRAFANA_CLOUD_MIMIR_TENANT_ID}" \
					  --key="${GRAFANA_CLOUD_RULER_TOKEN}" \
					  --namespaces=waddle \
					  rules/mimir/*.yaml
					lokitool rules sync \
					  --address="${GRAFANA_CLOUD_LOKI_ADDRESS}" \
					  --id="${GRAFANA_CLOUD_LOKI_TENANT_ID}" \
					  --key="${GRAFANA_CLOUD_RULER_TOKEN}" \
					  --namespaces=waddle \
					  rules/loki/*.yaml
					echo "Alert rules synced to Grafana Cloud rulers."
				"""#]
			inputs: ["rules/**", "env.cue"]
		}
		// Publish dashboards to the stable Waddle folder. Folder lookup plus
		// stable dashboard UIDs and overwrite=true make repeated syncs safe.
		dashboardsSync: schema.#Task & {
			command: "bash"
			args: ["-c", #"""
					set -euo pipefail
					: "${GRAFANA_CLOUD_URL:?missing Infisical waddle-ci /grafana-cloud/URL (see dashboards/README.md)}"
					: "${GRAFANA_CLOUD_DASHBOARDS_TOKEN:?missing Infisical waddle-ci /grafana-cloud/DASHBOARDS_TOKEN}"
					grafana_url="${GRAFANA_CLOUD_URL%/}"
					folder_response="$(mktemp)"
					trap 'rm -f "${folder_response}"' EXIT

					# Resolve the folder BEFORE ever creating it, in three steps:
					# 1) by its stable uid; 2) by unique title in the folder
					# listing; 3) create it. Ensure-by-create cannot lead here:
					# a create colliding on uid answers 412 version-mismatch
					# (409 only covers title collisions), and Grafana Cloud has
					# been observed serving folders that list fine but 404 on
					# the by-uid endpoint (the post-merge #1327 sync failed on
					# exactly that), which only the listing fallback survives.
					folder_uid=""
					folder_lookup_status="$(curl -sS -o "${folder_response}" -w '%{http_code}' \
					  "${grafana_url}/api/folders/uid/waddle" \
					  -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}")"
					if [ "${folder_lookup_status}" = "200" ]; then
					  folder_uid="$(jq -er '.uid' "${folder_response}")"
					else
					  # Fall back to the listing: first by the stable uid (covers a
					  # renamed title and the observed list-ok/uid-endpoint-404
					  # state), then by unique title. Several folders titled
					  # Waddle is an ambiguity a human must resolve — creating
					  # yet another folder would strand the existing ones.
					  curl --fail-with-body -sS "${grafana_url}/api/folders" \
					    -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}" \
					    > "${folder_response}"
					  folder_uid="$(jq -r \
					    '[.[] | select(.uid == "waddle")] | if length == 1 then .[0].uid else "" end' \
					    "${folder_response}")"
					  if [ -z "${folder_uid}" ]; then
					    title_matches="$(jq -r '[.[] | select(.title == "Waddle")] | length' "${folder_response}")"
					    if [ "${title_matches}" -gt 1 ]; then
					      echo "Refusing to sync: ${title_matches} folders titled \"Waddle\" and none with uid \"waddle\"; resolve the duplicates manually." >&2
					      exit 1
					    fi
					    if [ "${title_matches}" = "1" ]; then
					      folder_uid="$(jq -er '[.[] | select(.title == "Waddle")] | .[0].uid' "${folder_response}")"
					    fi
					  fi
					fi
					if [ -z "${folder_uid}" ]; then
					  folder_status="$(curl -sS -o "${folder_response}" -w '%{http_code}' \
					    -X POST "${grafana_url}/api/folders" \
					    -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}" \
					    -H 'Content-Type: application/json' \
					    --data '{"uid":"waddle","title":"Waddle"}')"
					  case "${folder_status}" in
					    200|201)
					      folder_uid="$(jq -er '.uid' "${folder_response}")"
					      ;;
					    *)
					      echo "Grafana folder creation failed with HTTP ${folder_status}:" >&2
					      cat "${folder_response}" >&2
					      exit 1
					      ;;
					  esac
					fi

					for dashboard_file in dashboards/*.json; do
					  dashboard_status="$(jq -c --arg folder_uid "${folder_uid}" \
					    '{dashboard: (. + {id: null}), folderUid: $folder_uid, overwrite: true}' \
					    "${dashboard_file}" \
					    | curl -sS -o "${folder_response}" -w '%{http_code}' \
					        -X POST "${grafana_url}/api/dashboards/db" \
					        -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}" \
					        -H 'Content-Type: application/json' \
					        --data-binary @-)"
					  case "${dashboard_status}" in
					    2??) ;;
					    *)
					      echo "Grafana dashboard sync failed for ${dashboard_file} with HTTP ${dashboard_status}:" >&2
					      cat "${folder_response}" >&2
					      exit 1
					      ;;
					  esac
					  echo "Synced ${dashboard_file} to Grafana folder Waddle."
					done
					# The repo is the single source of truth: any dashboard left in
					# the Waddle folder whose uid no longer exists in
					# dashboards/*.json was deleted or renamed in source control and
					# is pruned.
					local_uids="$(jq -r '.uid' dashboards/*.json)"
					# The jq folderUid re-check is deliberate defense-in-depth for
					# this destructive loop: if the server ever ignored the
					# folderUIDs query parameter, the client-side filter still
					# confines the prune to the Waddle folder.
					remote_uids="$(curl --fail-with-body -sS \
					  "${grafana_url}/api/search?type=dash-db&folderUIDs=${folder_uid}&limit=1000" \
					  -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}" \
					  | jq -r --arg folder_uid "${folder_uid}" \
					      '.[] | select(.folderUid == $folder_uid) | .uid')"
					# validate-dashboards.sh enforces this charset for every
					# repo-owned uid, so this skip can only fire for dashboards
					# created outside this pipeline.
					for remote_uid in ${remote_uids}; do
					  if [[ ! "${remote_uid}" =~ ^[A-Za-z0-9_-]+$ ]]; then
					    echo "Skipping prune of dashboard with unexpected uid ${remote_uid@Q} (not URL-safe)." >&2
					    continue
					  fi
					  if ! grep -qx "${remote_uid}" <<< "${local_uids}"; then
					    delete_status="$(curl -sS -o "${folder_response}" -w '%{http_code}' \
					      -X DELETE "${grafana_url}/api/dashboards/uid/${remote_uid}" \
					      -H "Authorization: Bearer ${GRAFANA_CLOUD_DASHBOARDS_TOKEN}")"
					    case "${delete_status}" in
					      2??) echo "Pruned dashboard ${remote_uid} (no longer in source control)." ;;
					      *)
					        echo "Failed to prune dashboard ${remote_uid} with HTTP ${delete_status}:" >&2
					        cat "${folder_response}" >&2
					        exit 1
					        ;;
					    esac
					  fi
					done
					echo "All dashboards synced to Grafana Cloud."
				"""#]
			inputs: ["dashboards/**", "env.cue"]
		}
	}
}

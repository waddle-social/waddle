# Waddle dashboards-as-code

Grafana dashboards live here as reviewable JSON and are the single source of
truth for the Waddle folder in Grafana Cloud (issue #1327). Each file has a
stable dashboard UID, so publishing it again updates the existing dashboard
and preserves links and history.

## Pipeline

- **Every PR** touching `dashboards/**` runs
  `scripts/validate-dashboards.sh` (the `dashboardsLint` task in the
  `pullRequest` pipeline in `../env.cue`). Invalid JSON, missing required
  fields, duplicate UIDs, and unexpectedly empty panel lists fail the PR.
- **Every main push** touching `dashboards/**` ensures the **Waddle** Grafana
  folder exists and posts every dashboard to `/api/dashboards/db` (the
  `dashboardsSync` task in the `default` pipeline). Stable UIDs and
  `overwrite: true` make the sync idempotent. The sync then prunes any
  dashboard left in the Waddle folder whose uid no longer appears in
  `dashboards/*.json`, so deleting (or re-uid-ing) a board here removes the
  old one from Grafana on the next push.
- A production rollout also posts an organization annotation tagged `deploy`
  and `waddle` after the GitOps artifact push (`deployAnnotation` depends on
  both push tasks, so a failed push never gets a deploy marker). The overview
  dashboard queries the `deploy` tag and renders those events as vertical
  markers.

## Dashboard status

| File | Dashboard | Status |
|---|---|---|
| `01-overview.json` | Waddle overview | Panel-complete. |
| `02-delivery-reliability.json` | Waddle delivery reliability | Panel-complete, including ingress authority decisions, aliases, retries, GC, latency, and unresolved effects for #1657; table metrics include `ingress_effect_receipts`. |
| `04-client-experience.json` | Waddle client experience | Panel-complete; all signals come from Faro in Loki. |
| `05-calls.json` | Waddle calls | Panel-complete: setup, tokens and gates, webhooks and teardown, reconciliation, SFU capacity, and media quality. |
| `06-state-inventory.json` | Waddle server — long-lived state inventory | Migrated from `scripts/` with its existing `waddle-state-inventory` UID. |
| `07-actors.json` | Waddle actors | Panel-complete: actor progress and lifecycle, registry mailboxes, connection actor and transport health, and tenant database writer hold, wait and gap by call site (#3312). |

Dark panels are real queries that intentionally render no data until their
producer lands or their first event occurs; the calls dashboard includes SFU
token denials and call-control rate-limit rejections that remain empty until
their first increment. Only a dashboard whose own `tags` array contains `skeleton`
may have an empty `panels` array.

## Required credentials (operator setup, once)

`dashboardsSync` and `deployAnnotation` resolve their credentials from
**Infisical** (project `waddle-cloud`, environment `prod`, folder
`/ci/grafana-cloud`) through cuenv's Infisical contributors. CI logs in with
GitHub Actions OIDC. Set these secrets:

| Secret | Meaning |
|---|---|
| `URL` | Grafana Cloud stack base URL (for example, `https://waddlesocial.grafana.net`) |
| `DASHBOARDS_TOKEN` | Grafana Cloud service-account token with dashboard write and annotation write access on the stack, plus permission to read/create the `Waddle` folder |

The `RULER_TOKEN` in the same folder is intentionally separate:
its Mimir/Loki ruler scopes cannot publish dashboards or annotations.

## Adding a dashboard

1. Add one JSON file with a unique, stable, kebab-case `uid`, a non-empty
   `title`, a `tags` array containing `waddle`, and a non-empty `panels` array.
2. Add the Prometheus and/or Loki datasource template variables used by its
   panels. Keep `schemaVersion` at the repository's current Grafana schema.
3. Open a PR. Dashboard lint runs automatically; sync happens after merge to
   `main` when the dashboard inputs changed.

# waddle.cloud GitOps OCI Bundle

This directory is the source for the Flux OCI bootstrap artifact pushed to:

- `oci://ghcr.io/waddle-social/waddle/gitops:latest`

Render the bundle locally before publishing:

```bash
kubectl kustomize infrastructure/waddle.cloud/gitops
```

Publish it manually, together with the SFU bundle it pins (needs `flux` and
`yq`):

```bash
echo "$GITHUB_TOKEN" | docker login ghcr.io -u YOUR_GITHUB_USERNAME --password-stdin

python3 infrastructure/waddle.cloud/scripts/publish_gitops.py \
  infrastructure/waddle.cloud/gitops \
  --source="$(git config --get remote.origin.url)" \
  --revision="$(git rev-parse --short HEAD)"
```

Verify the published artifact:

```bash
flux pull artifact oci://ghcr.io/waddle-social/waddle/gitops:latest \
  --output /tmp/waddle-gitops-artifact

find /tmp/waddle-gitops-artifact -maxdepth 2 -type f | sort
```

## The SFU bundle

`livekit-sfu/` is a bundle of its own, `gitops-livekit-sfu`. `gitopsPush`
publishes it first and writes its digest into `livekit-sfu-source.yaml` of the
root bundle it publishes next, so the cluster changes SFU bundle only when it
applies a new root bundle. The file in Git has no digest.

**Not in effect while the root step is suspended** (see below): the source in
the cluster then has no digest and follows `gitops-livekit-sfu:latest`, so an
SFU change reaches production within minutes of its merge.

This keeps the two bundles in step. It is not a defence against stolen
registry credentials: the root bundle itself is followed by its `latest` tag.

## The root step is suspended

The `bootstrap` Kustomization, which applies the top level of this bundle, has
been suspended in production since April 2026 (#2961). The Kustomizations it
created still follow new bundles, but a change to a top-level file here does
not reach the cluster by itself.

**Do not resume it as it is.** It prunes, and these Kustomizations from its
last run are no longer in the bundle. Compared with the cluster on 2026-12-20:

| Kustomization | Resuming deletes |
| --- | --- |
| `infra-cloudnative-pg` | The namespace `cnpg-system`: the CloudNativePG operator and the PostgreSQL cluster `waddle` with its volumes (reclaim policy `Delete`) |
| `infra-waddle-namespace` | The namespace `waddle`, with the Secrets left in it |
| `infra-waddle-server` | Only the Kustomization. It is suspended itself, so Flux leaves what it manages |

Decide first what to keep. Flux leaves the resources of a Kustomization that
is suspended when it is deleted, so suspending the first two before resuming
`bootstrap` keeps them. This is read from the source of kustomize-controller
v1.8.2, the version in production, and has not been tried.

## Image rollouts

Flux applies image digests, never moving tags, so a Deployment rolls exactly
when its pipeline publishes a new build. Each image pipeline publishes its own
artifact from `main`:

| Artifact | Published by | Contents | Applied by |
| --- | --- | --- | --- |
| `gitops-waddle-operator` | `operator/env.cue` `publishGitops` | `waddle-operator/` (CRDs included) with the operator digest | `infra-waddle-operator` |
| `gitops-waddle-next-server-image` | `server/env.cue` `publishWaddleNextServerImage` | `waddle-next-server-image/` with the server digest | `infra-waddle-next-server-image` |

Edits to `waddle-operator/` therefore ship with the next operator build (they
trigger one), and the copy of `waddle-operator/` in the
bootstrap bundle is not applied. The rest of `waddle-next/` ships in this
bundle; `infra-waddle-next` substitutes `${WADDLE_NEXT_SERVER_IMAGE_DIGEST}` and the
`${WADDLE_NEXT_EXT_*_DIGEST}` extension module digests
from the `waddle-next-server-image` ConfigMap, so a literal `${` in
`waddle-next/` must be written `$${`.

Ordering:

- CRDs and the operator Deployment are one revision, and Flux applies the CRDs
  first.
- The server pipeline publishes the waddle-next digest only after the operator
  artifact contains the last operator change in the same commit and has been
  published for ten minutes (`server/scripts/operator_rollout_gate.py`).
  `infra-waddle-next` also depends on `infra-waddle-operator`, so it waits while
  the operator rolls.

Check what is deployed:

```bash
flux get sources oci -n flux-system
kubectl -n waddle-operator-system get deploy waddle-operator \
  -o jsonpath='{.spec.template.spec.containers[0].image}{"\n"}'
kubectl -n flux-system get configmap waddle-next-server-image -o yaml
kubectl -n waddle-next get waddleserver waddle -o jsonpath='{.spec.image.digest}{"\n"}'
```

## Secrets

Every ExternalSecret reads from the `infisical` `ClusterSecretStore`:
Infisical Cloud EU, project `waddle-cloud` (slug `waddle-cloud-v-jld`),
environment `prod`. Reference keys by folder (`key: livekit/API_KEY`).

Infisical uses one project per audience. Each machine identity is a member of
exactly one project, so a leaked credential never reaches another project's
secrets. This holds on every Infisical plan, because it doesn't depend on
path-scoped roles.

| Project | Identity | Reads |
| --- | --- | --- |
| `waddle-cloud` | `eso-production` (Universal Auth, Viewer) | External Secrets Operator |
| `waddle-bootstrap` | `waddle-cloud-cli` (Universal Auth, Member) | `waddle.cloud` CLI |
| `waddle-ci` | `github-actions` (OIDC Auth, Viewer) | cuenv in GitHub Actions |

`waddle.cloud` bootstrap copies `INFISICAL_ESO_CLIENT_ID` and
`INFISICAL_ESO_CLIENT_SECRET` from `waddle-bootstrap` into
`external-secrets/infisical-universal-auth`.

`waddle-cloud` layout, environment `prod`. Folders are per upstream provider,
so a shared value is rotated in one place:

```
├── cloudflare/      API_TOKEN
├── cloudflare-r2/   ACCESS_KEY_ID, SECRET_ACCESS_KEY
├── grafana-cloud/   OTLP_ENDPOINT, OTLP_USERNAME, OTLP_PASSWORD
├── livekit/         API_KEY, API_SECRET, WEBHOOK_KEY, WEBHOOK_SECRET, TURN_SHARED_SECRET,
│                    STORE_PASSWORD, STORE_SENTINEL_PASSWORD
├── apple/           APNS_KEY_P8
├── github/          APP_WEBHOOK_SECRET
├── scaleway/        KMS_AUTH_TOKEN
├── openfga/         PRESHARED_KEY
└── waddle-server/   SESSION_KEY, OCCUPANT_ID_SECRET
```

`waddle-bootstrap` layout, environment `prod` (`secrets.secretPath: /`;
cluster-scoped values sit under `/<environment>`):

```
/                SCW_ACCESS_KEY, SCW_SECRET_KEY, INFISICAL_ESO_CLIENT_ID/SECRET,
│                TELEPORT_GITHUB_CLIENT_ID/SECRET, NETBIRD_SETUP_KEY
└── production/  TALOS_SECRETS_YAML, TALOS_CONTROL_PLANE_CONFIG_YAML,
                 TALOS_WORKER_CONFIG_YAML, TALOSCONFIG_YAML
```

Set multi-line values (for example `APNS_KEY_P8`) from a file with the
Infisical CLI's `NAME=@path` form, or paste them in the web UI. Don't pass them
through shell arguments.

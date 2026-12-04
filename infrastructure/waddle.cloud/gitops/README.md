# waddle.cloud GitOps OCI Bundle

This directory is the source for the Flux OCI bootstrap artifact pushed to:

- `oci://ghcr.io/waddle-social/waddle/gitops:latest`

Render the bundle locally before publishing:

```bash
kubectl kustomize infrastructure/waddle.cloud/gitops
```

Publish it manually:

```bash
echo "$GITHUB_TOKEN" | docker login ghcr.io -u YOUR_GITHUB_USERNAME --password-stdin

flux push artifact oci://ghcr.io/waddle-social/waddle/gitops:latest \
  --path="./infrastructure/waddle.cloud/gitops" \
  --source="$(git config --get remote.origin.url)" \
  --revision="$(git rev-parse --short HEAD)"
```

Verify the published artifact:

```bash
flux pull artifact oci://ghcr.io/waddle-social/waddle/gitops:latest \
  --output /tmp/waddle-gitops-artifact

find /tmp/waddle-gitops-artifact -maxdepth 2 -type f | sort
```

## Image rollouts

Flux applies image digests, never moving tags, so a Deployment rolls exactly
when its pipeline publishes a new build. Each image pipeline publishes its own
artifact from `main`:

| Artifact | Published by | Contents | Applied by |
| --- | --- | --- | --- |
| `gitops-waddle-server` | `server/env.cue` `publishContainerImage` | `waddle-server/` (the SpiceDB cluster and its CNPG database only; the old Postgres-backed server release is removed) | `infra-waddle-server` |
| `gitops-waddle-operator` | `operator/env.cue` `publishGitops` | `waddle-operator/` (CRDs included) with the operator digest | `infra-waddle-operator` |
| `gitops-waddle-next-server-image` | `server/env.cue` `publishWaddleNextServerImage` | `waddle-next-server-image/` with the server digest | `infra-waddle-next-server-image` |

Edits to `waddle-operator/` therefore ship with the next operator build (they
trigger one), and the copies of `waddle-server/` and `waddle-operator/` in the
bootstrap bundle are not applied. The rest of `waddle-next/` ships in this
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

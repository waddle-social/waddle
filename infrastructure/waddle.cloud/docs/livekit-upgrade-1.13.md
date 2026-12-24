# LiveKit v1.13.11 maintenance upgrade (#1532)

This is a single-pod, in-place upgrade. Embedded TURN remains configured as
before. The per-release coturn component (#1447) and client SDK updates are
separate work.

## Before the maintenance window

- [x] Confirm v1.13.11 is the latest stable 1.13 patch and review its release notes (2026-12-08).
- [x] Render the production HelmRelease values with the chart and an equivalent
  webhook key; boot the linux/amd64 image with strict configuration, test keys
  and a test TLS certificate. Verify the HTTP readiness and Prometheus endpoints.
  Passed 2026-12-08; see the config gate evidence below.
- [x] Select the config gate and rollback fallback: there is no independent
  preview SFU in the checked-in infrastructure. The old preview host was retired
  ([cutover record](../../../docs/runbooks/waddle-next-cutover.md)), and the
  chat deployment targets the production backend (`chat/wrangler.jsonc`).
  No preview call was attempted against the shared SFU.
- [ ] Announce the maintenance window and record the pre-upgrade call, TURN and
  monitoring baseline.

## Config gate evidence (2026-12-08)

From `infrastructure/waddle.cloud` at the 0.2.0 chart revision, render using
the HelmRelease's actual `spec.values` and substitute only the secret-derived
webhook key name. The same inputs render with chart 0.3.0.

```sh
helm template livekit-sfu charts/livekit-sfu \
  -f <(yq '.spec.values' gitops/livekit-sfu/helmrelease.yaml) \
  --set webhook.apiKey=config-gate-webhook \
  | yq -r 'select(.kind == "ConfigMap") | .data."config.yaml"'
```

Booted the rendered config as `LIVEKIT_CONFIG` in the official
`livekit/livekit-server:v1.13.11` linux/amd64 image (Docker emulation on
arm64), without the permissive configuration flag. Used dummy room and
webhook key pairs in `/etc/livekit/keys/keys.yaml` (mode 0440), a self-signed
TURN certificate for `turn.waddle.social` and its key at the chart's
`LIVEKIT_TURN_CERT` / `LIVEKIT_TURN_KEY` paths, and production-like container
security settings: UID/GID 1000, read-only root filesystem, writable
`/tmp`, dropped capabilities except NET_BIND_SERVICE.

- Started v1.13.11 on HTTP 7880 and Prometheus 6789.
- TURN started with TLS 443, UDP 30478 and relay range 30000–40000;
  strict config accepted the empty restricted-peer CIDR list and 3600s TTL.
- Readiness returned HTTP 200; `/metrics` exposed
  `livekit_room_total`, `livekit_participant_total` and node counters.
- Local Docker NAT could not validate the discovered external IP; LiveKit
  fell back to the node IP and started. This is a config/listener gate,
  not evidence of public ICE reachability, live TLS trust, real media,
  webhook delivery or Grafana scraping.

## During the window

Merge the upgrade PR only in the announced window: the production pipeline
publishes both the chart and the GitOps bundle independently. The new chart
is `0.2.0`, outside the previous release's `0.1.x` selector, and the new
HelmRelease selects it exactly. This avoids selecting a strict-config chart
with the old image while the artifacts are arriving. Wait for both artifacts
to be available and Flux reconciliation to complete; wait for the single
LiveKit pod to become ready; confirm the running image version.

- [ ] Connect a 1:1 call and a group call with media from web and a native client.
- [ ] Verify screen sharing.
- [ ] Observe a webhook delivery at waddle-server (#1616).
- [ ] Verify the metrics are scraped and call alerts remain quiet.
- [ ] Confirm TURN is no worse than the baseline (real relay validation is #1447).

## Rollback

The [chart README](../charts/livekit-sfu/README.md#rollback) has the
general steps for rolling back a chart version, an image or values, through
Flux or by hand, and their effect on live calls. The steps below are specific
to this upgrade.

Trigger rollback if the pod crash-loops or calls fail to connect for 10 minutes
after rollout. Restore the v1.11.0 image **and** its compatible chart configuration
(including `prometheus_port` and the previous permissive config flag). Bump the
chart version again (e.g. 0.2.1), update the HelmRelease to reference it exactly, publish both
artifacts and confirm Flux reconciles the pod. There is no Redis or persisted SFU
state to migrate back. Repeat the call and monitoring checks.

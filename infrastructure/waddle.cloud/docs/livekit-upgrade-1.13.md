# LiveKit v1.13.11 maintenance upgrade (#1532)

This is a single-pod, in-place upgrade. Embedded TURN remains configured as
before; shared coturn (#1447) and client SDK updates are separate work.

## Before the maintenance window

- [ ] Confirm v1.13.11 is the latest stable 1.13 patch and review its release notes.
- [ ] Render the production HelmRelease values with the chart and an equivalent
  webhook key; boot the linux/amd64 image with strict configuration, test keys
  and a test TLS certificate. Verify the HTTP readiness and Prometheus endpoints.
- [ ] Establish whether preview uses the shared production SFU. If it does, use
  an isolated release for a real preview call or explicitly rely on the config
  gate and rollback instead. Never upgrade the shared SFU as a preview test.
- [ ] Announce the maintenance window and record the pre-upgrade call, TURN and
  monitoring baseline.

## During the window

Merge the upgrade PR only in the announced window: the production pipeline
publishes both the chart and the GitOps bundle. Wait for Flux reconciliation
and the single LiveKit pod to become ready; confirm the running image version.

- [ ] Connect a 1:1 call and a group call with media from web and a native client.
- [ ] Verify screen sharing.
- [ ] Observe a webhook delivery at waddle-server (#1616).
- [ ] Verify the metrics are scraped and call alerts remain quiet.
- [ ] Confirm TURN is no worse than the baseline (real relay validation is #1447).

## Rollback

Trigger rollback if the pod crash-loops or calls fail to connect for 10 minutes
after rollout. Restore the v1.11.0 image **and** its compatible chart configuration
(including `prometheus_port` and the previous permissive config flag). Bump the
chart version again, update the HelmRelease to reference it, publish both
artifacts and confirm Flux reconciles the pod. There is no Redis or persisted SFU
state to migrate back. Repeat the call and monitoring checks.

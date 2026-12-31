# LiveKit release policy

[LiveKit dependency updates](../../../.github/workflows/livekit-renovate.yml)
runs Renovate daily at 05:17 UTC on `main`. Operators can also run it
manually on `main`. It opens PRs and never approves or merges them. It uses
the repository's Actions token. Keep **Allow GitHub Actions to create and
approve pull requests** enabled. A maintainer must [approve workflow runs
on bot-created PRs](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow#triggering-a-workflow-from-a-workflow)
before the required PR smoke check can run.

## Review every bump

1. Compare each pin with its latest stable upstream release. **Green** means
   the current minor, **yellow** one minor behind, **red** two or more minors
   behind. Treat an older major as red. Prioritize red upgrades and review
   security fixes immediately, including patches on green components.
2. Read every intervening release note marked `ATTENTION` before bumping.
   TURN once allowed a one-minor grace period. Future releases may give
   no grace. Record any configuration change and rollback steps in the PR.
3. Check the generated files below and run the affected client's call tests.
   For Apple, follow the [call media checks](../../../apps/apple/README.md#call-media).
   For a server bump, validate the rendered production config and test
   real calls including TURN and signed webhook delivery.
4. Until [#1537](https://github.com/waddle-social/waddle/issues/1537)
   provides call-safe rollouts, merge a server bump manually in a quiet
   window with no active calls. Changing the GitOps image can roll production
   even when the HelmRelease chart selector stays pinned.
5. A shared SFU bump raises the minimum for dedicated SFUs. Announce
   the requirement and record the publication date and deadline under
   [#3331](https://github.com/waddle-social/waddle/issues/3331). The notice
   period for existing deployments starts when the supporting chart is
   published and lasts 60 days unless a security release requires less time.
   New dedicated SFUs must meet the new minimum at setup.

## Update boundaries

| Pin | Expected PR contents |
| --- | --- |
| SFU and chart companions | Image pins in chart defaults and any GitOps overrides, chart patch version, `appVersion` for the SFU and `waddle.social/component-versions`. Moving the shared release onto a new chart is a separate change of `version` in `gitops/livekit-sfu/helmrelease.yaml`, merged in a window with no calls. |
| Web | `livekit-client` and `@livekit/track-processors` in `chat/package.json` with root `bun.lock`. |
| Android | `io.livekit:livekit-android` through the shared `livekit` version in `apps/android/gradle/libs.versions.toml`. |
| Apple | Exact `packages.LiveKit.exactVersion` in `apps/apple/project.yml`, the XcodeGen project and its workspace `Package.resolved`, including the WebRTC and FFI pins. |
| Linux | `livekit` in `apps/linux/Cargo.lock` plus `Cargo.toml` when the current range needs changing. |

The store's image is `store.image` in the chart's values. Before merging a
bump of it, or of the SFU or recorder it serves, repeat the
[store trial](../scripts/store-trial/README.md) on the branch of the bump. It
takes the store and the SFU from the chart. The recorder is not in the chart
yet, so pass the new one with `--recorder-image` and change the default in
`trial.py`.

Coturn's image is `coturn.image` in the chart's values. Before merging a
coturn image bump, run the [coturn trial](../charts/livekit-sfu/README.md#coturn)
on the branch of the bump with `bash scripts/coturn-trial/trial.sh` from
`infrastructure/waddle.cloud`. The trial takes the image and configuration
from the chart.

When the recorder and captioning worker land, put their images in
`recorder.image` and `captioning-worker.image`.
Use adjacent `repository` and `tag` keys as for the SFU: a versioned tag
followed by `@sha256:` and the digest of the image index. The chart rejects
a tag without a digest. Keep overrides in the same shape. The
[chart README](../charts/livekit-sfu/README.md#rules-for-future-components)
lists the rest of the rules for components, probes included.
For captions, use `livekit-agents` in `pyproject.toml` or `requirements*.txt`,
or `@livekit/agents` in a Bun workspace. These rules stay idle until the
corresponding pins exist. Update the rules and fixtures in the introducing
PR if a component uses a different format.

## Verify locally

Run from the repository root. Extraction needs no write credentials.
Without a GitHub token the Swift pin appears in extraction but its tag
lookup is skipped.

```sh
bunx --package renovate@45.34.3 renovate-config-validator --strict --no-global renovate.json
LOG_LEVEL=debug bunx --package renovate@45.34.3 renovate --platform=local --dry-run=extract
bun test scripts/livekit-renovate.test.ts
```

The [post-upgrade tasks](https://docs.renovatebot.com/configuration-options/#postupgradetasks)
run once per branch. Only the two generator commands are allowed.
To reproduce an update in a disposable checkout, apply the new image pins
and run `bun scripts/sync-livekit-chart.ts` once, or change the exact Swift
version and run `bun scripts/sync-livekit-swift.ts` on a Mac with Xcode
and XcodeGen 2.49.0. Resolve any artifact update warning before merging.

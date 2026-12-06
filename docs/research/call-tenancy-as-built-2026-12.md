# Call tenancy as built, and what still assumes one tenant

Research for [#3270](https://github.com/waddle-social/waddle/issues/3270), part of the map [#3268](https://github.com/waddle-social/waddle/issues/3268). Read at `main` commit `88996e60c`, 2026-12-06.

Paths are relative to the repository root. `server/crates/` is shortened to `crates/` in the tables.

## How to read this

- **Verified** means the statement comes from reading the code at the cited lines.
- **Inferred** means it follows from the code read but the path was not traced end to end, or it rests on LiveKit behaviour that was not checked against LiveKit's source.
- Nothing was run. No test, server, SFU or client was started for this note.
- Client coverage is uneven. The shared Rust client core (`waddle-xmpp-client` and its FFI and WASM bindings) was read. The per-app call code in `chat/`, `apps/apple`, `apps/android` and `apps/linux` was searched for hosts, service addresses and discovery calls, not read in full.

## Correction to the map

The map's "Not yet specified" list says the `WaddleTenant` CRD does not project `spec.calls` into the manifest. It does. #3201 (`58d3f7448`) added it after #3195 was written:

- CRD types: `operator/crates/waddle-operator-crd/src/waddle_tenant.rs:330` (`TenantCallsSpec`), `:374` (`TenantSfuSpec`), `:660` (`spec.calls`).
- Projection: `operator/crates/waddle-operator/src/tenant_projection.rs:118` copies `wt.spec.calls` into the manifest; test at `:1109`.

What the operator does not do is listed under "Operator and CRD" below.

## As built

Verified unless marked.

**Manifest.** A tenant manifest may carry a `calls` block: `enabled`, `maxConcurrentRooms`, `maxParticipantsPerRoom`, `tokenTtlSeconds`, and an optional `sfu` block for a dedicated SFU (`crates/waddle-server/src/server/tenancy_bootstrap.rs:85-128`). Out-of-range values or an unusable `sfu` block disable that tenant only (`tenant_routing.rs:1139-1150`, `tenant_calls.rs:29-56`). An absent block means calls on, no limits, shared SFU.

**Token mint.** `TenantCallsPolicy::authorize` (`crates/waddle-sfu/src/tenant_calls.rs:47-79`) runs before both production mint sites: the Muji `session-initiate` (`crates/waddle-xmpp/src/protocol/handlers/jingle/implementation.rs:966`) and the 1:1 transport rewrite (`:1730`). It checks, in order: calls enabled, the room belongs to the requester's tenant, the tenant's room count, the room's participant count. Counts come from the SFU's in-process registry, not a separate store. The tenant TTL can shorten the token but not extend it.

**Room ownership.** One rule decides which tenant a call belongs to (`CallRoomOwner`, `tenant_calls.rs:107-145`): a MUC room JID belongs to the tenant that runs its MUC service; a 1:1 room named `<initiator bare JID>::<sid>` belongs to the initiator's tenant.

**`SfuRouter`.** Every consumer holds one `SfuRouter` (`crates/waddle-sfu/src/router.rs:81`), built at `crates/waddle-server/src/server/http.rs:1380-1387`. Methods that name a call route by room name to the owning tenant's dedicated SFU, or to the shared SFU when the tenant has none. TURN methods route by the requester's account. `active_calls` is the union over all SFUs (`router.rs:183-189`). The tenant-to-SFU lookup is `TenantHostResolver` (`tenant_routing.rs:476-505`).

**Dedicated SFU.** Built from `calls.sfu` when the routing table is built (`tenant_sfu.rs:126-181`, `:208-228`). Secrets are file names under `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/`. An unchanged block keeps the running SFU object and its registry across reloads; a changed one builds a new object with an empty registry.

**Webhooks.** One endpoint, `/api/v1/livekit/webhook`. The handler reads only `room.name` from the unverified body, picks that room's tenant's webhook secret, verifies, then requires the verified event's room to equal the peeked one (`routes/livekit_webhook.rs:136-218`). The dedupe ledger is per tenant (`:255-282`). A room of no served tenant is acknowledged and dropped (`:227-244`).

**TURN and XEP-0215.** The extdisco handler asks the router for the requester's endpoint and credentials (`crates/waddle-xmpp/src/protocol/handlers/extdisco.rs:100-134`). A tenant with a dedicated SFU gets its own host, ports and secret; everyone else gets the shared ones.

**Teardown and reconcile.** The durable teardown drain picks the executor of the SFU that holds the call (`router.rs:521-531`). The reconcile pass runs every SFU's reconciler in turn and sums the results (`router.rs:484-505`).

**Metrics.** `waddle.call.setup.*`, `waddle.call.webhook.events`, `waddle.call.rooms.active` and `waddle.call.participants.active` carry a bounded `tenant` label (`crates/waddle-xmpp/src/telemetry/call.rs:131-180`, `:346-360`; sampler in `call_tenant_gauge.rs`).

**Operator.** `WaddleTenant.spec.calls` has the manifest's shape and is projected unchanged (see the correction above).

**Clients.** Clients never configure an SFU address. The LiveKit URL and token arrive in the Jingle transport, TURN through XEP-0215, and the group-call service address through service discovery of the room's host (`crates/waddle-xmpp-client/src/discovery/services.rs:307-325`). No hardcoded call host was found in the call code of any of the four clients (searched, not read in full).

## Gaps

Each row: where, what it assumes, what breaks. "Dedicated" means a tenant with `calls.sfu`.

### Server: calls across tenants

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 1 | `crates/waddle-xmpp/src/protocol/handlers/jingle/implementation.rs:118-126`, `:330-343` | A Jingle peer is on the sender's own domain or is the sender's own mixer `calls.<own domain>`. | A 1:1 call between accounts of two co-hosted tenants is refused with `feature-not-implemented` ("single-domain only"). Verified. |
| 2 | Same file `:134-152`, `:697-712`, `:639` | A Muji room is on `muc.<sender's domain>` and the mixer is `calls.<sender's domain>`. | A member of a room hosted by another tenant cannot join that room's call: addressing the room's mixer fails gate 1, addressing the own mixer fails the room gate with `bad-request`. This is the "calls in rooms on another tenant" item of the map. Verified. |
| 3 | `crates/waddle-sfu/src/tenant_calls.rs:57-59`, `:137-145` | The requester's tenant owns the room. | Even with gates 1 and 2 opened, the mint check returns `forbidden` for any room of another tenant. Quota, TTL and metrics label are all taken from the requester's tenant (`StanzaContext.calls`, `.tenant`), so a cross-tenant join needs a decision on whose policy and quota apply. Verified. |
| 4 | `crates/waddle-sfu/src/router.rs:112-119`, `:259-262`, `:475-477` | TURN is chosen by the requester's account, and the call's SFU by the room. | Today both resolve to the same tenant because of gaps 1 to 3. Once a cross-tenant call exists, a participant gets TURN credentials for their home tenant's relay while the media runs on the room tenant's SFU. Inferred. |

### Server: default tenant and process-wide values

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 5 | `crates/waddle-server/src/server/http.rs:1334-1412`; `crates/waddle-sfu/src/config.rs:195-244` | The shared `LIVEKIT_*` SFU exists. | Without it no call handler is registered and no router is built, so a deployment where every tenant has a dedicated SFU still needs a shared SFU. Calls cannot be enabled per tenant only. Verified. |
| 6 | `crates/waddle-sfu/src/router.rs:456-466` | `ws_url()`, `turn_host()` and `webhook_secret()` have one answer. | They answer for the shared SFU. The only production caller found is the extdisco fallback (`extdisco.rs:130`), which is not reached while every SFU answers `turn_endpoint` (`livekit.rs:3689`). A new caller would silently get shared values for a dedicated tenant. Verified. |
| 7 | `crates/waddle-server/src/server/tenant_routing.rs:489`; `routes/livekit_webhook.rs:93` | A delivery or call with no parsable room name belongs to the default tenant. | Room-less deliveries are verified with the default tenant's secret and run against the default tenant's ledger. This is a default-tenant fallback of the kind #2927 rules out. Verified. |
| 8 | Same as 7, plus `crates/waddle-sfu/src/webhook.rs:141-155` | Every delivery that matters carries `room.name`. | LiveKit Egress and Ingress deliveries carry their room inside `egressInfo` / `ingressInfo`, not in `room` (inferred from LiveKit's payload shape, not checked against its source). From a dedicated SFU they would be verified with the wrong secret, answered `401`, counted as `signature_failed` and fire `LiveKitWebhookRejections`. Recording on a dedicated SFU cannot report back through this endpoint as built. |
| 9 | `crates/waddle-sfu/src/tenant_calls.rs:140`; `crates/waddle-xmpp/src/protocol/handlers/jingle/implementation.rs:150-152` | A tenant's MUC service is `muc.<tenant domain>`. | True for every manifest tenant (`tenant_routing.rs:1059`). The default tenant's MUC domain can be set with `WADDLE_MUC_DOMAIN` (`config.rs:127-131`, `tenant_routing.rs:1053-1056`); routing uses the configured value (`tenant_routing.rs:483`) but the policy check, the Muji room gate and the gauge use the literal `muc.` form. With an override, the default tenant's group calls fail the gate and its rooms count as `unknown`. Verified. |
| 10 | `crates/waddle-server/src/server/tenant_sfu.rs:27`, `:177-178` | A dedicated SFU's token and TURN lifetimes are constants. | Token lifetime is fixed at the crate default and TURN at 3600 s; `LIVEKIT_TOKEN_TTL_SECONDS` and `LIVEKIT_TURN_TTL_SECONDS` do not apply, and only `tokenTtlSeconds` can shorten the token. There is no per-tenant TURN lifetime. Verified. |
| 11 | `crates/waddle-server/src/server/tenant_sfu.rs:104-124`, `:208-228` | An SFU's registry lives as long as its configuration. | Any change to `calls.sfu` or a secret builds a new SFU object with an empty registry: live calls are no longer counted against limits, shown in gauges or reconciled by registry. Adding or removing `calls.sfu` while calls are up moves routing to another SFU than the one holding the media. Both are documented in `docs/operations/tenant-calls.md` ("Rollout") as accepted limits. Verified. |
| 12 | `crates/waddle-sfu/src/tenant_calls.rs:60-77` | Check then mint is close enough to atomic. | Concurrent joins can overshoot a limit (documented). Each replica counts its own registry, so with more than one server replica the limits are per replica, not per tenant. Inferred from the registry being in-process (`call_tenant_gauge.rs:3`). |
| 13 | `crates/waddle-xmpp/src/protocol/handlers/jingle/implementation.rs:231-249`, pending-invite and mixer-session maps | Rate limits, pending 1:1 invites and mixer sessions are process-wide in-memory maps. | Keys are JIDs, so tenants do not collide, but budgets and prune thresholds are shared by all tenants of the process and none is a tenant quota. Verified for the limiter construction; the maps were not read in full. |
| 14 | `crates/waddle-server/src/server/routes/websocket/handlers/iq/disco_info/calls_mixer.rs:16-48` | Every tenant offers calls. | The mixer's `disco#info` does not consult the tenant's calls policy (no reference to it in the file). A tenant with `calls.enabled: false` still advertises a call service, so clients show call controls and get `service-unavailable` on use. The map says clients need no per-tenant feature check; this is the one place the server could tell them. Verified by absence in that file. |

### Server: metrics and alerts

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 15 | `crates/waddle-xmpp/src/telemetry/call.rs:82-116`, `:388-520`; `session_janitors/implementation.rs:1929-1933` | One deployment-wide series is enough. | No `tenant` label on `sfu_token.minted`, `sfu_token.denied`, `admin.call_failed`, `control.rate_limited`, `teardown.*`, `reconcile.*`. No label says which SFU. A dedicated SFU whose admin API is failing is indistinguishable from the shared one. Verified. |
| 16 | `infrastructure/waddle.cloud/rules/mimir/waddle-reliability.yaml:160-197` | Alerts sum across tenants. | `CallSetupFailureRate`, `CallSetupRoomNotFound`, `LiveKitWebhookRejections`, `LiveKitWebhookSilent` and `LiveKitAdminCallFailing` are deployment-wide. One tenant's dark webhook path or failing dedicated SFU is masked by other tenants' traffic (the `LiveKitWebhookSilent` runbook says so). The `LiveKitWebhookRejections` runbook still describes one shared secret. No quota alert exists. Verified. |
| 17 | `crates/waddle-server/src/server/call_tenant_gauge.rs:49-52` | A call's tenant is found by the `muc.<domain>` rule. | Same consequence as gap 9 for the default tenant with a MUC override; also each replica reports only its own registry. Verified. |
| 18 | No file: absence | The shared SFU's own metrics are the SFU metrics. | The SFU network policy admits scrapes from `grafana-alloy` for the one `livekit` namespace (`gitops/livekit-sfu/networkpolicy.yaml:45-49`). Nothing scrapes or alerts on a dedicated SFU. Verified for the shared one; absence for dedicated. |

### Operator and CRD

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 19 | `operator/crates/waddle-operator/src/tenant_projection.rs:79-118`; `tenant_controller.rs:672` | A dedicated SFU already exists somewhere. | The operator projects `spec.calls` and checks that the named Secret keys exist. It does not deploy, size, check or report on the SFU, its TURN service, or any companion (Egress, Redis, speech-to-text). The map's rule "a manifest without the companion set is rejected" has no place to live yet: neither the CRD nor the manifest has fields for companions. Verified. |
| 20 | `infrastructure/waddle.cloud/gitops/waddle-next/waddletenant-*.yaml` | No tenant sets `calls`. | No deployed tenant has a `spec.calls` block (searched), so the policy and dedicated-SFU paths have not been exercised on the cluster. Verified by search. |

### `livekit-sfu` chart and gitops

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 21 | `infrastructure/waddle.cloud/gitops/livekit-sfu/` (all files) | One SFU per cluster. | One `HelmRelease`, namespace `livekit`, fixed hostnames, fixed gateway sections, one TURN certificate, one `ExternalSecret`. Nothing is templated per tenant. A dedicated SFU is hand-built. Verified. |
| 22 | `gitops/livekit-sfu/helmrelease.yaml:47-70`; `charts/livekit-sfu/values.yaml:46-66`, `:91-103` | The SFU owns node ports 30881, 30882 and 30478 and the relay range 30000 to 40000. | Node ports are cluster-wide. A second release of the chart on the same cluster collides unless every port and the relay range are re-chosen and the matching network policy rewritten. Verified. |
| 23 | `gitops/livekit-sfu/networkpolicy.yaml:99-105` | The webhook target is the `waddle` server in `waddle-next`. | A dedicated SFU in another namespace needs its own egress allowance to reach the webhook (noted in `docs/livekit-webhooks.md`), written by hand. Verified. |
| 24 | `charts/livekit-sfu/values.yaml:58-74`; `crates/waddle-sfu/src/turn.rs:1-10` | The chart's embedded LiveKit TURN serves the credentials the server mints. | The server mints TURN REST (coturn-style) credentials; the chart runs LiveKit's embedded TURN, which cannot validate them (the values file says so and points at #1447). `docs/operations/tenant-calls.md` tells a dedicated tenant to run coturn, which this chart does not deploy. So the chart cannot produce a dedicated SFU that matches the documented contract, and the shared SFU's XEP-0215 TURN entries do not authenticate. Verified from the comments and code; not tested. |
| 25 | `charts/livekit-sfu/templates/validations.yaml:24-26`; `values.yaml` (no Redis or Egress keys) | Single node, no Redis, no Egress. | The chart refuses `replicaCount` other than 1 and has no Redis, Egress or speech-to-text configuration. The companion set the map requires for a dedicated SFU does not exist for the shared one either. Verified. |
| 26 | `gitops/livekit-sfu/helmrelease.yaml:20-30` vs `docs/operations/tenant-calls.md` ("Webhook configuration") | Webhook key handling is the same for shared and dedicated. | The shared SFU signs webhooks with a separate `webhook-key` pair; the documented dedicated setup signs with the API key pair unless `webhookSecretFile` is set. Two conventions to keep straight when a dedicated SFU is built from this chart. Verified. |

### Clients

| # | Where | Assumes | What breaks |
| --- | --- | --- | --- |
| 27 | `crates/waddle-xmpp-client/src/discovery/services.rs:316-324` | The room's own host lists the mixer to use. | For a room on another tenant the shared core resolves `calls.<room's tenant>` and all three FFI/WASM clients send the Muji `session-initiate` there (`chat/src/lib/calls/call-store.ts:1246-1299`, `apps/apple/Waddle/Bridge/FFIXmppPort+Calls.swift:162-171`, `apps/android/.../CallSignaling.kt:183-194`). The server refuses it (gap 1). The clients are already shaped for cross-tenant room calls; the server is not. Verified for the core and the call sites. |
| 28 | `crates/waddle-xmpp-client/src/discovery/services.rs:160-164` | A room's host is its MUC domain minus the first label. | Holds for `muc.<tenant>`. For a default tenant with a `WADDLE_MUC_DOMAIN` that is not a one-label subdomain of the account domain, a visitor from another deployment or tenant finds no call service. Verified. |
| 29 | `crates/waddle-xmpp-client-ffi/src/calls.rs:443-452`; `chat/src/lib/calls/ice-servers.ts` | ICE servers come from the account's own server. | Correct today. It becomes gap 4 on the client side once a call can run on another tenant's SFU: the client has no way to ask the room's tenant for TURN. Verified for the FFI; the web file was found by search and not read. |
| 30 | `apps/linux/FEATURE_PARITY.md:95-101`, `:108` | One account, 1:1 audio. | Linux has no group (Muji) calls, video or screen share, does not use the call lifecycle report, and with several accounts live "calls ring only for the shown account". An account on a second tenant does not ring. Verified from the parity file, not from the code. |
| 31 | All four clients | A refused call needs no special handling. | No client code was found that distinguishes `calls_disabled` (`service-unavailable`), quota (`resource-constraint`) or foreign room (`forbidden`) from a generic failure. Not verified: this was a search, and the error mapping in each app was not read. Treat as a question for the per-client tickets. |

## What was not looked at

- The Muji membership gate (`jingle_muji_gate.rs`), the voice-grant reconciler (`sfu_voice_reconcile.rs`) and the teardown drain's effects were not read in full.
- The Apple, Android and web call state machines beyond their service discovery and signalling call sites.
- LiveKit's own behaviour (webhook payload shapes for Egress and Ingress, embedded TURN authentication) is taken from comments in this repository and general knowledge, not from LiveKit's source.
- Multi-replica behaviour of the registry and the limits.

## Sources

- Code at `main` `88996e60c`, cited inline.
- PRs [#3195](https://github.com/waddle-social/waddle/pull/3195), [#3197](https://github.com/waddle-social/waddle/pull/3197), [#3198](https://github.com/waddle-social/waddle/pull/3198), [#3200](https://github.com/waddle-social/waddle/pull/3200), and #3201 (operator projection).
- `docs/operations/tenant-calls.md`, `infrastructure/waddle.cloud/docs/livekit-webhooks.md`.
- Issue [#2927](https://github.com/waddle-social/waddle/issues/2927) for the tenancy rule.

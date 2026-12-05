# Per-tenant calls policy

A tenant's manifest `calls` block says whether the tenant may use audio and
video calls, how much of the SFU it may hold, and how long the join tokens it
is minted live. It is enforced where the server mints a LiveKit join token (a
1:1 Jingle `session-initiate` / `session-accept`, or an XEP-0272 Muji
`session-initiate`), from the SFU's live registry. There is no separate
counter, so a restart or a manifest reload applies the limits to the calls
already in progress.

```json
{
  "tenantId": "a.example",
  "calls": {
    "enabled": true,
    "maxConcurrentRooms": 10,
    "maxParticipantsPerRoom": 25,
    "tokenTtlSeconds": 300
  }
}
```

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` refuses every call join of the tenant. |
| `maxConcurrentRooms` | none | Most rooms of the tenant with a participant at once. At least 1. |
| `maxParticipantsPerRoom` | none | Most participants registered in one room. At least 2: a call has two parties. |
| `tokenTtlSeconds` | the SFU's lifetime | Join-token lifetime, 30 to 3600 seconds. |

A manifest that omits `calls` has calls on with no limit of its own. An
unknown field under `calls` makes the manifest unparseable, and a value out of
range disables that tenant (reason `invalid_calls` on
`xmpp.tenancy.manifest.rejected`, with the field named in the warning log);
other tenants are unaffected.

## What is refused, and how

| Condition | Stanza error |
| --- | --- |
| `enabled: false` | `cancel` `service-unavailable` |
| Room belongs to another tenant's domain | `auth` `forbidden` |
| `maxConcurrentRooms` reached by a new room | `wait` `resource-constraint` |
| `maxParticipantsPerRoom` reached by a new participant | `wait` `resource-constraint` |

The refusal is an IQ error to the Jingle request, and no token is minted and
no participant is registered. Call-setup metrics count it as
`calls_disabled`, `calls_quota_exceeded` or `not_authorized`.

- A tenant's rooms are the calls whose name is on its domain: a MUC room on
  `muc.<tenant domain>`, or a 1:1 call whose initiator (`<bare JID>::<sid>`) is
  an account of the tenant. A room that is already in use is not a new room, and
  a participant already in a room may be minted again (a refresh), so neither
  trips a limit.
- At every mint the room's domain must belong to the requesting tenant, whatever
  the manifest says; a room name of another tenant is refused with `forbidden`.
- `tokenTtlSeconds` shortens the token. It never extends it: the shorter of the
  tenant's value and the SFU's own `LIVEKIT_TOKEN_TTL_SECONDS` applies.
- Limits are checked against the registry at the moment of the request, so
  requests in flight at the same instant can overshoot a limit by a few.

The tenant still shares the deployment's one SFU and its API key. Per-tenant SFU
endpoints and credentials are not part of this block.

## Webhook routing

LiveKit is one SFU with one webhook key, so every tenant's webhooks arrive at
the one `/api/v1/livekit/webhook` endpoint. After the signature is verified,
the server routes each delivery to its tenant by the room name LiveKit reports,
the same rule the join-token check uses:

| Room name | Tenant |
| --- | --- |
| `<room>@muc.<tenant domain>` | the tenant that runs that MUC service |
| `<initiator bare JID>::<sid>` | the tenant whose accounts include the initiator |
| absent, or neither shape | the default tenant |

Each tenant keeps its own delivery ledger (`webhook_deliveries`, in the tenant's
own database, rows keyed by tenant). A delivery is deduplicated against its own
tenant's ledger only, so two tenants may receive the same LiveKit event id and
each processes its own. There is no process-wide ledger.

A delivery whose room belongs to no tenant this deployment serves (a tenant
that was removed, or a room another deployment on the same SFU owns) is
acknowledged with `200` and dropped without effects, counted as
`waddle.call.webhook.events{outcome="unknown_tenant"}` and logged at `warn`.
The condition is permanent, so a non-2xx would only make LiveKit retry it. A
sustained rate means the SFU is shared with a deployment that does not post to
the same webhook, or a manifest was removed while its calls were live. A
delivery for a served tenant whose runtime is not built yet (a routing reload in
flight) gets `503`, and LiveKit's retry finds it.

The SFU reconciliation pass does not use the ledger and is unchanged.

## Metrics

Calls metrics carry the bounded `tenant` attribute described in
`docs/operations/server-metrics.md`: a served tenant's id (at most 32 of them)
or `unknown`, never a JID, room name, call id or event id. It reuses the shared
`TenantLabel`, so a tenant past the label cap, a tenant a reload removed, and a
delivery or request no tenant owns are all `unknown`.

| Metric | Kind | Other attributes | Meaning |
| --- | --- | --- | --- |
| `waddle.call.setup.attempted` | counter | none | Jingle `session-initiate`s of the tenant. |
| `waddle.call.setup.ok` | counter | none | Setups that produced a usable session. |
| `waddle.call.setup.failed` | counter | `reason` | Setups that failed. A tenant with calls off counts `calls_disabled`; a room or participant limit counts `calls_quota_exceeded`. |
| `waddle.call.webhook.events` | counter | `event`, `outcome` | LiveKit deliveries by routed tenant. Deliveries that fail verification, and `unknown_tenant`, are `tenant="unknown"`. |
| `waddle.call.rooms.active` | gauge | none | Rooms of the tenant with a registered participant. |
| `waddle.call.participants.active` | gauge | none | Participants in those rooms. |
| `waddle.call.active.snapshot_time` | gauge | none | Unix time of the last complete active-call snapshot; no `tenant`. |

The two active gauges are sampled every 15 s from the in-process SFU registry,
attributing each call to a tenant by the rule the room limit uses. Every served
tenant is published on every sample, zeros included, so an idle tenant reads 0
rather than no data. They exist only where an SFU is configured, and each
replica reports its own registry, so sum across pods for a deployment total.
Compare `waddle.call.rooms.active` with `maxConcurrentRooms` to see how close a
tenant is to its limit.

Startup zero-registers only the `tenant="unknown"` series of the setup and
webhook counters: the served set is published after startup and changes with
manifest reloads, so a tenant's own series appears with its first call. The
reliability alerts (`CallSetupFailureRate`, `LiveKitWebhookRejections`,
`LiveKitWebhookSilent`) sum across `tenant` and remain deployment-wide; break
them down by `tenant` when one fires. Per-tenant quota alerting is a follow-up:
`sum by (tenant) (increase(waddle_call_setup_failed_total{reason="calls_quota_exceeded"}[1h]))`
is the query to build it on once an operator picks a threshold.

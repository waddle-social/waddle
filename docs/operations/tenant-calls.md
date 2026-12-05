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

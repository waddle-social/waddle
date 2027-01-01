# Per-tenant calls policy

A tenant's manifest `calls` block says whether the tenant may use audio and
video calls, how much of the SFU it may hold, and how long the join tokens it
is minted live. The two limits are the tenant's calls quota. They are counted
in the owning tenant's database, which every server replica shares, so they
hold for the whole deployment and apply to the calls already in progress
after a restart or a manifest reload.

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
| `enabled` | `true` | `false` refuses new call bindings; existing bound calls may join while their provider drains. |
| `maxConcurrentRooms` | the deployment default | Most calls of the tenant at once, not counting those nobody joined ([how it is counted](#how-the-quota-is-enforced)). At least 1. |
| `maxParticipantsPerRoom` | the deployment default | Most participants in one room call. At least 2: a call has two parties. |
| `tokenTtlSeconds` | the SFU's lifetime | Join-token lifetime, 30 to 3600 seconds. |

The block also carries the tenant's call settings: recording, captions, guests,
visitors, retention and two more limits. See [Call settings](#call-settings).
The [participant notice contract](../../server/docs/specs/call-participant-notices.md)
defines delivery, language, consent and the client minimum.

A manifest that omits `calls` has calls on with no limit of its own, so the
deployment defaults below apply to it. An unknown field under `calls` makes
the manifest unparseable. A value out of range turns off
that tenant's calls and nothing else of the tenant: it is served as with
`enabled: false`, the reason `invalid_calls` is counted on
`xmpp.tenancy.manifest.rejected`, and the warning log names the field. At
startup and after each reload, one more warning, "tenants served with their
calls off", lists every such tenant and its reason in tenant order. Other
tenants are unaffected. A `calls.sfu` that cannot be built is the exception: it
disables the whole tenant, see [Invalid configuration](#invalid-configuration).

## Administering live calls

An owner addresses the tenant's bare server JID with one of five XEP-0050
commands. A deployment operator can use the same commands on any active tenant
served here. The target domain selects the inventory, quotas and audit trail.

| Command | Effect |
| --- | --- |
| `urn:waddle:admin:calls:list:0` | Show live calls, their bound SFUs, participant counts and tenant quota use. |
| `urn:waddle:admin:calls:end:0` | Select one binding and request its termination. |
| `urn:waddle:admin:calls:end-all:0` | Confirm termination of the tenant's live calls. |
| `urn:waddle:admin:audit:list:0` | Read a page of the tenant's call audit trail. |
| `urn:waddle:admin:audit:export:0` | Export a page of the same records as JSON over XMPP. |

**Only enable operators if the deployment controls the default tenant's
accounts, manifest and every sign-in provider.** A provider that can sign
someone in to a listed account can give them power over calls on every
tenant. In multi-tenant mode even the default tenant takes its providers from
its manifest. Leave `WADDLE_DEPLOYMENT_OPERATORS_FILE` unset if that trust
cannot be guaranteed.

Provision and verify each account before listing it. Set the variable to a
deployment-managed JSON file outside tenant-controlled directories on each
replica. This example assumes `WADDLE_XMPP_DOMAIN=a.example`.

```json
[
  {"account": "alex@a.example", "id": "a59ac544-75ba-451d-a94a-451db1a5c25b"}
]
```

Use a canonical bare account JID on the default XMPP domain and a unique,
stable, nonzero UUID. The server checks that the domain still belongs to
the deployment's default tenant. The UUID identifies the operator in the
audit trail. It does not authenticate them. Remove the grant before changing
account ownership, changing providers or [retiring the account](account-retirement.md).
Keep the same UUID if the same operator changes accounts. Never reassign it
to another person.

An unreadable file, duplicate account or ID, or even one account outside the
default domain invalidates the entire list. Invalid configuration prevents
startup. At runtime the server checks the file on discovery and each command
step for eligible callers. It denies operator access while the file is invalid
and warns once until the next successful read. Independent tenant owner
rights still apply. Replace the file atomically on every replica to grant
or revoke access. Use `[]` to revoke all operators.

This role grants no server affiliation, room permissions, media tokens or
other administration commands. When a caller holds both roles, the call
command records the operator UUID. Each live-call command stage is audited in the
addressed tenant only. The first accepted termination fixes the actor and
reason through retries, even after revocation. The bound SFU receives an
admin token with subject `waddle:operator-end-call` or `waddle:owner-end-call`.
Participants see the [role that ended the call](../../server/docs/specs/call-participant-notices.md)
without the operator's account or UUID.

### Reading and exporting the call audit trail

Address the list or export node to the tenant's server domain. Both accept
a single XEP-0004 submit form with `FORM_TYPE` set to the command node.
Omitting the form requests the first unfiltered page. Each filter is optional.
Combine filters to narrow the results. Unknown or repeated fields, malformed
cursors and invalid ranges return `bad-request`.

| Field | Match |
| --- | --- |
| `from_ms`, `until_ms` | Unix milliseconds, inclusive start and exclusive end. |
| `event_type` | Exact event name, such as `participant_joined`. |
| `actor`, `subject` | Exact account JID, occupant ID, guest JID or invitation ID. Actors can also be operator UUIDs or service names. Subject includes individual mute-all targets. |
| `room`, `call_id`, `binding_id` | Bare room JID, reusable call ID or exact call incarnation UUID. |
| `page_size` | 1 to 100 records, default 25. |
| `after_cursor` | Opaque continuation from the previous page. |

The server returns newest records first, breaking ties by descending record
UUID. Repeat the same request with the last processed item's `next_cursor`
as `after_cursor`. An empty cursor ends the result set. This allows clients
to resume a partially processed export. List rows include `record_id`,
`occurred_at_ms`, `event_type`, `room`, `call_id`, `binding_id`, `payload_json`,
`correlation_id` and `trace_id`. Export rows carry a `record_json`
field whose object contains the same metadata and a nested `payload` object.
Only call records appear. The server stores no export file.

Every operator page, even an empty one, records the operator UUID, time
and requested filters in the addressed tenant's trail as `operator_audit_read`
or `operator_audit_exported`. If that write fails, the server withholds the
page. A tenant owner's own reads do not add entries.

## What is refused, and how

| Condition | Stanza error |
| --- | --- |
| `enabled: false` (new call, or incumbent past its drain deadline) | `cancel` `service-unavailable` |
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
  tenant's value and the SFU's own lifetime applies (`calls.sfu.tokenTtlSeconds`
  for a dedicated SFU, `LIVEKIT_TOKEN_TTL_SECONDS` for the shared SFU).

## How the quota is enforced

- **Room limit.** A call counts from the moment it starts until it ends, unless
  nobody joins it. The count is taken in the same database transaction that records the new call,
  so calls started at the same instant, on any replica, cannot exceed the
  limit. A start that fails before its join token is issued frees its slot at
  once. A call nobody has joined stops counting two minutes after the last
  attempt to join it was admitted. It is not ended: a person who joins it later on a
  still valid token gets in, and it counts again from then on. Late joins can
  therefore take a tenant over its limit; no new call starts until it is
  below the limit again.
- **Participant limit, bounded.** For a room call the server counts the
  participants the SFU has reported as joined, plus those given a join token
  in the last two minutes who have not joined yet. The count is taken in the
  transaction that issues the token. Someone who joins on an older, still
  valid token is not in that count, so each join token also carries the limit
  as the room's `maxParticipants` and the SFU refuses a join into a full
  room. Recorders do not take a seat.
- A 1:1 call has two parties and is not counted against the participant
  limit. Its join tokens still carry the cap.
- Rooms are never created ahead of time on the SFU: LiveKit creates a room
  when its first participant joins and applies the cap from that
  participant's token. This relies on LiveKit's documented behavior for the
  `roomConfig` token claim; it has not been tested against a running SFU.
  Whether a later join changes the cap of a room that is already open is
  also untested, so after changing `maxParticipantsPerRoom` assume open rooms
  keep their cap until they end.
- A dedicated SFU that ignores the claim leaves only the server's count.

## Viewers

A viewer is a call participant who can watch and listen but cannot publish a
microphone, camera or screen share. The server decides this at every join
token and again on every change of role or room configuration: a room
occupant without voice gets a subscribe-only grant, and the SFU refuses a
publish from a client that tries anyway. That grant is the enforcement; a
client may also label such a participant "Viewer" and disable its capture
controls, but whether it does depends on the client and its version.

**Only a moderated room has viewers.** Voice follows XEP-0045:

| Room | MUC role | In a call |
| --- | --- | --- |
| moderated | moderator, participant | publisher |
| moderated | visitor | viewer |
| unmoderated | moderator, participant, visitor | publisher |

In an unmoderated room every occupant has voice, the MUC visitor role
included, so everyone in its call can publish. To run a call with a
viewer-only audience:

1. Make the room moderated (`muc#roomconfig_moderatedroom`).
2. Keep the audience in the MUC visitor role. In a moderated room an
   occupant with no affiliation joins as a visitor. An occupant with the
   member affiliation joins as a participant and can publish, so either leave
   the audience unaffiliated or have a moderator revoke each member's voice
   (set the role to `visitor`). Owners and admins join as moderators.
3. Grant voice (the participant role) to each presenter. A moderator can
   grant or revoke voice during the call; the SFU permission follows without
   a rejoin, and the SFU unpublishes a revoked presenter's tracks.

Turning moderation off in the room configuration gives every occupant voice
at once, so every viewer of a call in progress becomes a publisher.

The MUC visitor role is not the `visitorsEnabled` setting. That setting, and
the `visitor` subject in the audit trail, mean an account of another tenant.
Such an account is a publisher or a viewer by the same table, from its role
in the room.

A 1:1 call has no viewers: both parties publish.

A members-only room cannot have a viewer-only audience by affiliation alone,
since every occupant is at least a member and joins with voice. A revoked
voice lasts for that occupant's session in the room: a member who leaves and
rejoins gets the participant role again.

### Viewers and capacity

**A viewer takes a seat.** `maxParticipantsPerRoom` counts everyone in the
call, and the cap each join token carries to the SFU does too. A room limited
to 25 holds 25 people in total, whether 2 or 20 of them publish. There is no
separate limit on publishers.

A viewer costs the SFU less than a publisher but not nothing: the SFU still
forwards every subscribed track to them. Do not plan capacity on the
assumption that viewers are free; measure it.
`waddle.call.participants.active` reports the two kinds apart, and
`waddle.call.sfu_token.minted` counts the join tokens of each kind (see
[Metrics](#metrics)). Read them beside the SFU's own CPU and egress bandwidth
for the same period to learn what a viewer costs on your hardware.

### Viewers in the audit trail

Every `participant_joined` record carries `media_access`, `publisher` or
`viewer`: what the participant could do when they joined. A voice grant or
revoke for someone in the call adds a `participant_media_access_changed`
record with the new value, once the SFU has confirmed it. The record names
the room's voice decision as its actor, not the moderator. The
[call audit specification](../../server/docs/specs/call-audit.md#media-access)
has the exact rules and their limits. `media_access` is independent of the
record's subject kind: a `visitor` subject (an account of another tenant) can
be a publisher, and a `member` can be a viewer.

## Deployment defaults

A tenant whose manifest leaves a limit out gets the deployment's default for
that limit. Set the defaults in the server's environment (in the Helm chart,
under `config.extraEnv`):

| Variable | Default | Meaning |
| --- | --- | --- |
| `WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_ROOMS` | none | `maxConcurrentRooms` for a tenant that sets none. At least 1. |
| `WADDLE_CALLS_DEFAULT_MAX_PARTICIPANTS_PER_ROOM` | none | `maxParticipantsPerRoom` for a tenant that sets none. At least 2. |

An unset variable leaves that limit off. A value that is not a whole number
in range stops the server at startup. A manifest cannot switch a default off;
to exempt one tenant, give it a higher limit of its own. Every replica must
run with the same values.

Without a `calls.sfu` block the tenant shares the deployment's SFU and its API
key (`LIVEKIT_*`). A tenant that needs its own SFU, URL, key and TURN service
sets `calls.sfu`, below.

The shared SFU is optional. A deployment without `LIVEKIT_*` still runs its
call service: a tenant with `calls.sfu` calls on its own SFU, and a tenant
without one has no SFU to use. Each tenant offers calls only when calls are on
for it and it has an SFU. Otherwise its server lists no `calls.<domain>` mixer
in service discovery, the mixer answers `item-not-found` (`forbidden` to an
XEP-0215 request from outside a call), the server advertises no call features, and new calls are unavailable. The server domain's XEP-0215
requests and call lifecycle reports return `service-unavailable`. The server
domain uses the connection's calls policy from bind time. After a reload turns
calls on, those TURN requests are refused until the client reconnects.

## Call relay credentials

Ask the call's bare mixer address, `calls.<tenant domain>`, for XEP-0215
services or credentials. For a room call, use the mixer of the tenant that
owns the room. For a 1:1 call, use the mixer of the tenant of the account that
started it.

The mixer uses the requesting resource's latest admission to a live call
at that tenant. Clients can ask after session acceptance, before connecting
to LiveKit, and renew while their admission is active. Relay credentials never
come before the join token. In a 1:1 call the person called can ask once the
invitation arrives, and the caller once the call is accepted. A resource that
was never admitted, has no join token yet, hung up, left or was removed
receives `forbidden`, including for STUN-only requests.

After a server restart, a participant that is still connected receives
`forbidden` until the server has read the call from the SFU again. Ask again
after a short wait.

Turning visitors off blocks new visitor joins. Visitors already admitted
can still renew.

The relay host, ports and credential lifetime come from the SFU bound to
that call, including while the SFU drains.

## Call settings

What a tenant may set by policy for its calls. Every field is optional. A
tenant that sets none gets the deployment's default. This server release
reads, validates and resolves the settings; each is enforced by the feature
ticket named in the last column, so until that feature exists the setting has
no effect.

```json
{
  "tenantId": "a.example",
  "calls": {
    "recordingEnabled": true,
    "recordingRetentionDays": 30,
    "captionsEnabled": false,
    "defaultLanguage": "nb-NO",
    "guestsEnabled": true,
    "visitorsEnabled": false,
    "auditRetentionDays": 730,
    "maxGuestInvitationLifetimeSeconds": 86400,
    "maxConcurrentRecordings": 2,
    "maxConcurrentCaptionedCalls": 5
  }
}
```

| Field | Deployment default | Meaning | Enforced in |
| --- | --- | --- | --- |
| `recordingEnabled` | `true` | Calls of the tenant may be recorded. | #1565 |
| `recordingRetentionDays` | 90 | Days a recording is kept. At least 1, never above the deployment's maximum. | #1568 |
| `captionsEnabled` | `true` | Calls of the tenant may be captioned. | #1524 |
| `defaultLanguage` | `en` | Language tag (`en`, `nb-NO`) of readable notice text, and the caption language a call starts with. A moderator can change the caption language for a call (#3346). | #3333 (notice text), #1524 (captions) |
| `guestsEnabled` | `true` | Guests may join the tenant's calls. | #1574 |
| `visitorsEnabled` | `true` | Accounts of other tenants may be invited to the tenant's meetings, and may join its calls. | enforced now for meeting invitations, see [Visitors](#visitors) (#1571), and for joining calls (#3349) |
| `auditRetentionDays` | 365 | Days the tenant's audit trail is kept. At least 1, never below the deployment's minimum. | enforced now, see [Audit retention](#audit-retention) (#1520, #1569) |
| `maxGuestInvitationLifetimeSeconds` | 604800 (7 days) | Longest lifetime of an ad hoc guest invitation. At least 60, never above the deployment's value. | #1574 |
| `maxConcurrentRecordings` | 1 | Most recordings of the tenant running at once. 0 allows none. | #1565 |
| `maxConcurrentCaptionedCalls` | none | Most captioned calls of the tenant at once. 0 allows none. | #1524 |

- The built-in default language `en` is a placeholder: its value is set with
  the captions engine trial (#1524). The built-in value of
  `maxConcurrentCaptionedCalls` is set by the same trial.
- The two limits are per tenant across the deployment, beside
  `maxConcurrentRooms` and `maxParticipantsPerRoom`. The deployment's default
  for them is for its shared SFU: a tenant with its own (`calls.sfu`) has no
  limit unless it sets one.
- A room can never loosen its tenant's setting. Whether a room may tighten it
  is per feature.
- Turning a feature off deletes no existing data. A shorter retention applies
  to existing data at the next retention pass.
- Host controls, the waiting room, breakouts and scheduled meetings have no
  switch of their own here. Transcript retention is not a setting until transcripts exist
  (#1527).

### Visitors

A visitor is an account of another tenant that the same server process runs.
`visitorsEnabled` of the tenant that owns the meeting decides; the visitor's
own tenant has no say.

- **On:** an event's organiser can invite visitors to the event's meeting
  room, with at most 32 listed on an event at one time. They can enter it,
  read and write, and join its call. The Waddle apps do not show them the
  invitation: the organiser sends them the room's address.
- **Off:** the organiser's publish that would add a visitor is refused, and
  the event is left as it was. Nobody can make a visitor a member of a meeting
  room by hand either. A visitor cannot join a call in any room of the tenant.
  Turning it off removes nobody who was invited before, and nobody from a
  running call; a visitor who drops out of one cannot rejoin.
  To remove someone from a room that has been used, have an owner of the room
  remove them: nothing else does so reliably. Taking them off the event does
  not, and neither does cancelling it. A used room keeps its members, who can
  join and write until it is archived, 30 days later, and can join and read
  after that. Only a room nobody used is deleted when its event is cancelled.
- **On again:** admits nobody who was skipped or refused while it was off. The
  organiser takes the person off the event if they are listed, saves, then
  adds them again and saves.

**A visitor as the host of a call.** A visitor who is an owner, admin or
moderator of the room can lock and unlock its call, mute everyone, remove a
participant and raise the waiting-room level, as a local moderator can. This
needs the visitor's home on the tenant's `federation.trustedHomes`; see
[Guests as hosts](co-hosted-tenant-federation.md#guests-as-hosts-of-a-room).
What the visitor does is recorded in the audit trail of the tenant that owns
the room, with the visitor's account and tenant, and nowhere else. Turning
`visitorsEnabled` off also takes these commands from visitors.

It does not govern a room that is open to visitors by its own XEP-0045 rules,
nor accounts of other servers. The wire behaviour is in
[scheduled meetings](../../server/docs/specs/scheduled-meetings.md#attendees-of-another-tenant).

### Deployment defaults and bounds

Set them in the server's environment (in the Helm chart, under
`config.extraEnv`). When the operator runs the server, set the three bounds in
`WaddleServer.spec.calls`: `maxRecordingRetentionDays`, `minAuditRetentionDays`
and `maxGuestInvitationLifetimeSeconds`. The operator sets their variables
on the container itself, where no `spec.extraEnv` entry or Secret in
`extraSecretRefs` can change them; it refuses them in `spec.extraEnv`. An
unset variable keeps the built-in value.

| Variable | Built-in | Meaning |
| --- | --- | --- |
| `WADDLE_CALLS_DEFAULT_RECORDING_ENABLED` | `true` | `recordingEnabled` for a tenant that sets none. `true` or `false`. |
| `WADDLE_CALLS_DEFAULT_RECORDING_RETENTION_DAYS` | 90 | `recordingRetentionDays` for a tenant that sets none. At least 1. |
| `WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS` | none | The most days any tenant keeps a recording. Unset: no maximum. |
| `WADDLE_CALLS_DEFAULT_CAPTIONS_ENABLED` | `true` | `captionsEnabled` for a tenant that sets none. |
| `WADDLE_CALLS_DEFAULT_LANGUAGE` | `en` | `defaultLanguage` for a tenant that sets none. |
| `WADDLE_CALLS_DEFAULT_GUESTS_ENABLED` | `true` | `guestsEnabled` for a tenant that sets none. |
| `WADDLE_CALLS_DEFAULT_VISITORS_ENABLED` | `true` | `visitorsEnabled` for a tenant that sets none. |
| `WADDLE_AUDIT_RETENTION_DEFAULT_DAYS` | 365 | `auditRetentionDays` for a tenant that sets none. |
| `WADDLE_AUDIT_RETENTION_MIN_DAYS` | 30 | The least days any tenant keeps its audit trail. |
| `WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS` | 604800 | `maxGuestInvitationLifetimeSeconds` for a tenant that sets none, and the most any tenant may set. At least 60. |
| `WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS` | 1 | `maxConcurrentRecordings` for a tenant on the shared SFU that sets none. 0 or more, or `none` for no limit. |
| `WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_CAPTIONED_CALLS` | none | `maxConcurrentCaptionedCalls` for a tenant on the shared SFU that sets none. 0 or more, or `none`. |

A value out of range, an audit default below the audit minimum, or a recording
default above the recording maximum stops the server at startup. The operator
refuses defaults outside the bounds set in `WaddleServer.spec.calls`. Every
replica must run with the same values.

### What is refused

| Value | Where it is refused |
| --- | --- |
| `recordingRetentionDays` or `auditRetentionDays` of 0 | CRD, operator, server |
| `maxGuestInvitationLifetimeSeconds` below 60 | CRD, operator, server |
| `defaultLanguage` that is not a language tag | CRD, operator, server |
| A limit below 0 | CRD, operator, server |
| `recordingRetentionDays` above the deployment's maximum | operator, server |
| `auditRetentionDays` below the deployment's minimum | operator, server |
| `maxGuestInvitationLifetimeSeconds` above the deployment's value | operator, server |

The operator reports a value outside the fixed ranges as an invalid spec
(`SpecInvalid`) on the `WaddleTenant`, and one outside its server's bounds as
`InvalidCalls`, and never writes the invalid value to the manifest. A valid
last admitted manifest keeps serving. If a server's new bounds put an admitted
manifest outside them, the operator keeps serving it and reports `InvalidCalls`;
the server turns off that tenant's calls. A value the server refuses turns off
that tenant's calls, as above. Before raising the audit minimum or lowering the
recording maximum or invitation lifetime, check the manifests first.

### Policy changes in the audit trail

A change to any of the settings above is written to the tenant's audit trail
as one record per setting, naming the setting and the value in force before
and after. The value in force is compared, so a tenant that writes out the
deployment's default changes nothing, and a change of a deployment default
is a change for every tenant that follows it. The actor is the tenant
configuration: a manifest names no person.

- The server compares at startup, after every manifest reload and hourly. The
  tenant's database keeps the settings last compared; the comparison and its
  records commit together, so several replicas record a change once.
- The first settings a tenant's database sees are remembered without a
  record, as is a setting a later release adds. A tenant whose `calls` block is refused has no settings in force:
  nothing is recorded until it is valid again, and the change is then named
  against the last valid settings.
- While replicas run with different manifests or variables (a reload in
  progress, a rollout that changes a default), a pass on each side can record
  the change and its reversal. The trail then shows what each replica had in
  force.
- Only tenants with their own database are compared, as for retention.
- `enabled`, `maxConcurrentRooms`, `maxParticipantsPerRoom`, `tokenTtlSeconds`
  and `sfu` are not recorded as policy changes.

## Audit retention

Each tenant's audit trail (call records and moderation records, in the
tenant's own database) is kept for `calls.auditRetentionDays`, a [call
setting](#call-settings): the tenant's own value, else the deployment's
default (`WADDLE_AUDIT_RETENTION_DEFAULT_DAYS`). No tenant keeps less than the
deployment's minimum (`WADDLE_AUDIT_RETENTION_MIN_DAYS`): a manifest value
below it is refused, which turns off that tenant's calls and leaves its trail
alone until the value is valid.

An hourly pass deletes the records older than the tenant's retention, a
bounded number per pass. A shorter retention, from a manifest reload or a
restart with new variables, applies to the existing records at the next pass.
A tenant that a reload removed keeps its whole trail until it is purged.
Only tenants with their own database are swept. Every replica must run with
the same values.

## Locking a room call

A current room moderator can lock the live call from the room's host controls.
Clients discover one of `urn:waddle:call:lock:0` and `urn:waddle:call:unlock:0`
on the bare room JID and execute it in a single XEP-0050 step. The server
checks the moderator's role again when the command runs. Locking leaves room
membership, chat and current media connections unchanged.

The owning tenant records the lock and a reconnect list in one transaction.
If the SFU cannot be asked who is in the room, the command fails with
`service-unavailable` and the call stays unlocked.
The list holds the accounts in the call at that moment: those the SFU reports
in the room, those the audit trail shows as joined and not departed, and those
issued a token within the SFU join grace period (120 seconds). Listed accounts
can reconnect from any resource, also after a server restart. Someone who left
or lost their connection before the lock is not listed, even seconds before.
A moderator's removal still takes precedence.

A current room moderator can join a locked call: the server adds a
moderator's account to the list when they ask to join it. The entry stays
until the call is unlocked, even if the role is revoked in the meantime. A
moderator whose join is already under way when the call is locked can get the
locked refusal once; the next attempt succeeds.
Everyone else gets a `forbidden` IQ error that says the call is locked, before
any new token is issued.

**A token from before the lock does not get its holder in.** The server checks
the list before issuing a token and again before releasing it. When the SFU
reports a participant who is not on the list, the server removes that
participant from the call. This also happens on the periodic occupancy pass
(every 60 seconds) if the join report is lost. Until the removal runs, that
participant is briefly connected. The device gets no explanation at that
point; a new attempt to join returns the locked refusal. A moderator who
connects with a token from before the lock is removed the same way and gets
in on the next attempt. A removal already queued still runs if the call is
unlocked first, and the person can then rejoin.

Unlocking clears the reconnect list. Locking again takes a fresh snapshot.
Both commands write to the tenant's audit trail. In the audit trail a removal
caused by the lock appears as a participant removed for stale authorization.
Ending the call clears its admission state, so the next call in the room
starts unlocked.

## Tenant schema v16 rollout

**The waddle-next release operator owns the pre-merge backup and recovery
check.** The [server image pipeline and Flux](../../infrastructure/waddle.cloud/gitops/README.md#image-rollouts)
can roll out a successful build from `main` automatically. Opening a tenant
database upgrades it even when operator access is disabled. The v15 to v16
migration adds the optional webhook signer name to `call_sfu_providers` and
creates the `call_admission` table and two triggers. The admission decisions
belong to one call binding and are cleared when that binding ends.

### Before scheduling the outage

Merge the [ExternalSecret prerequisite](https://github.com/waddle-social/waddle/pull/3682)
separately. Wait for External Secrets to reconcile the new generation. The
existing server ignores the extra key. Check the generated Secret against
the shared SFU signer without printing either value. Run these checks with
the release operator's cluster context and shell tracing disabled.

```bash
set -euo pipefail
set +x
kubectl -n waddle-next wait --for=condition=Ready externalsecret/waddle-livekit-config --timeout=10m
server_key=$(kubectl -n waddle-next get secret waddle-livekit-config -o jsonpath='{.data.LIVEKIT_WEBHOOK_KEY}')
signer_key=$(kubectl -n livekit get secret livekit-sfu-api-keys -o jsonpath='{.data.webhook-key}')
test -n "$server_key" && test "$server_key" = "$signer_key" || exit 1
kubectl -n waddle-next get secret waddle-livekit-config -o json |
  jq -e '(.data.LIVEKIT_WEBHOOK_SECRET // "" | length) > 0' >/dev/null
unset server_key signer_key
```

A Ready condition can predate the manifest update. Record the synchronized
Secret resource version and successful comparison in the release log.
Verify distinct signing names across current, retained and draining SFUs
before the outage. A duplicate shared key can prevent startup. Do not
proceed if the key is missing, mismatched or still in use by another SFU.
The server reads the Secret through `envFrom` at pod creation. Updating
the Secret after startup does not refresh an existing pod's environment.

### Before merging

1. Assign a release operator and maintenance window. Confirm the live image
   digest, deployment UUID, tenant inventory and volume against the
   [WaddleServer manifest](../../infrastructure/waddle.cloud/gitops/waddle-next/waddleserver.yaml).
   The repository configures the `waddle-next/waddle` server with one Turso
   writer, PVC `waddle-next/waddle-data` and directory `/var/lib/waddle/tenants`.
   Verify the current image opens every tenant at v15. Check free space for
   the offline copy, the v16 admission table, its index and migration WAL.
2. Suspend automatic rollout through `flux-system/infra-waddle-next` and
   verify it stays suspended. Drain traffic and calls, set the managed
   WaddleServer to zero replicas, and verify that every writer and maintenance
   job has stopped. Keep writes stopped through the backup and cutover.
3. Take an offline backup of the entire volume, including all tenant files,
   WAL/SHM files, provisioning template and lineage metadata. Preserve matching
   configuration and secret versions in the protected recovery store. Use
   the deployment's verified storage backup mechanism. Snapshot CRDs alone
   do not establish that a usable snapshot class or backup exists.
4. Restore the backup to an isolated volume without production connectivity.
   With the previous image and matching configuration, verify that every
   expected tenant opens at its prior schema and passes lineage checks.
   Record the backup reference, UTC time, image digest, disk headroom,
   operator and verification result in the release log. Link that evidence
   from the PR without disclosing secrets. **Do not merge without it.**

### Cutover and recovery

After merge, verify the published digest corresponds to the intended revision.
Resume reconciliation with the new image and a single writer. Keep traffic
closed until all tenants have opened, migrated and passed readiness and
lineage checks. Check live-call listing, a moderator removal, an administrative
end and participant delivery. Confirm that the shared SFU delivers signed
participant and room events without `unknown_key` or signature errors and
that the server clears the call before reopening traffic.

The migration commits per tenant. If any file has advanced, keep old writers
off the volume and prefer a forward fix. A rollback to v15 requires stopping all
writers, preserving the upgraded files, explicitly authorizing the loss of
any writes since the backup and restoring the complete verified backup with
the prior image, configuration and deployment UUID. Verify every tenant
before reopening. Never edit `schema_version`, mix restored and upgraded
files or bypass a lineage failure.

## Tenant schema v17

The v16 to v17 migration adds one `media_access` column to each of
`call_audit_admissions` and `call_audit_participants` (see
[Viewers in the audit trail](#viewers-in-the-audit-trail)). Existing rows
read `publisher`. It creates no table, index or trigger and rewrites no row.

It is applied like every tenant migration: opening a tenant database with the
new binary upgrades that tenant in one transaction with its version stamp.
A binary that expects v16 does not open a v17 database, so rolling the image
back after any tenant has opened needs the same full restore as the
[v16 rollout](#tenant-schema-v16-rollout) describes. Take the backup that
section requires before the release that carries v17 reaches a server with
tenant data.

## Upgrade to durable call bindings (tenant schema v6)

This is a call-service cutover, not an uninterrupted rolling upgrade from a
binary predating durable bindings. The v5→v6 migration preserves existing
teardown rows, but their bindings are absent; it neither synthesizes bindings
for open provider rooms nor grants authority to old tokens. The new server
rejects unbound provider webhooks with `401`, will not manipulate such rooms
using a guessed current provider, and cannot recover their old teardown intents
as bound work. A legacy connected participant can continue exchanging media
even after the token used to join expires, so token expiry alone is not a
successful drain.

### Before switching binaries

1. Schedule a maintenance window. Record the accepted call settings and
   credentials for each tenant, the shared SFU, and any dedicated SFUs affected.
   Disable calls for the affected tenants in the **old** release (for
   operator-managed manifests, set `WaddleTenant.spec.calls.enabled: false`
   without discarding other settings). Wait until all serving replicas have
   accepted those manifests and confirm fresh media-token issuance is refused.
   If the old release cannot reliably fence issuance, suspend call traffic
   during the window instead. Do not allow an old replica to keep minting.
2. Let existing calls finish while the old server still owns their media
   state and can process its teardown intents. Check each actual LiveKit
   provider for remaining Waddle rooms/participants and the teardown queue
   for unsettled work (see Metrics below). If calls cannot finish naturally,
   the operator must explicitly terminate their media using the provider's
   normal administrative controls during the maintenance window. Wait for
   the longest lifetime of any token minted before admission closed (up to
   3600 seconds, plus clock-skew margin) and confirm absence again. Do not
   treat an unavailable provider or a zero in-memory registry gauge after a
   restart as confirmation of absence. Do not shut the old provider down or
   switch its credentials before this drain is verified.
3. Stop all old server replicas, including any worker opening tenant files.
   Take a consistent offline backup of the tenant data directory (tenant
   databases and any associated WAL/SHM state, provisioning template and
   lineage metadata) and the matching deployment configuration. Ensure that
   sufficient space is available both for that backup and for the in-transaction
   teardown-table rebuild. Do not run `migrate-control-db` again for already
   provisioned tenant databases.
4. Start only the new image, with calls still disabled. Tenant files migrate
   forward from v5 to v6 when opened, atomically per file. No separate owner
   Job is needed for this migration. Check successful tenant opening and
   readiness before restoring service; a failed migration must not be
   worked around by editing the schema-version marker. Ensure all replicas
   use the same accepted manifests.
5. Restore the recorded call policy as a live manifest update. Check actual
   new 1:1 and MUC setup and observe provider and teardown health. In both the
   web and Apple clients, start and end a room call, then start a second call
   in the same room. Confirm that each preparation and subsequent join
   completes, the new active call thread remains open, a second participant
   can join, and ending the second call clears its own presence and media.
   Only newly admitted calls receive durable binding IDs. Retain the offline
   backup and any old provider credentials still required by the deployment.

### Schema rollback

An old v5 binary refuses a v6 file, even if calls are disabled. There is no
down migration, and a binary-only rollback after any tenant file has migrated
is not safe. Prefer a forward fix or an image compatible with schema v6. A
rollback to the v5 image is possible without restoring data only if **no**
tenant database or template has been migrated. Otherwise stop all writers,
keep the v6 files intact, and use the pre-upgrade consistent backup under
the deployment's explicitly authorized restore procedure and lineage checks
([database lineage runbook](../../server/docs/operations/db-lineage.md)).
Restoring that backup discards all writes made since the backup; this must be
an explicit recovery decision, not an automatic fallback. Never decrement
`schema_version`, delete the new binding tables, or point the old release at a
partially upgraded directory to bypass the version check.

## Dedicated SFU

A tenant may run its own LiveKit deployment. Its `calls` block then names it:

```json
{
  "tenantId": "a.example",
  "calls": {
    "maxConcurrentRooms": 10,
    "sfu": {
      "wsUrl": "wss://livekit.a.example",
      "apiKey": "APIa1b2c3",
      "apiSecretFile": "livekit-api-secret",
      "webhookApiKey": "webhook-a",
      "webhookSecretFile": "livekit-webhook-secret",
      "turnHost": "turn.a.example",
      "turnTlsPort": 443,
      "turnUdpPort": 30479,
      "turnSharedSecretFile": "livekit-turn-secret",
      "tokenTtlSeconds": 600,
      "turnTtlSeconds": 7200
    }
  }
}
```

| Field | Default | Meaning |
| --- | --- | --- |
| `wsUrl` | required | Client-facing LiveKit URL; `wss://` only. The server derives the admin (Twirp) base URL from it. |
| `apiKey` | required | The LiveKit API key: the public id, the `iss` of join tokens. Not a secret. |
| `apiSecretFile` | required | File name of the API secret, at least 32 bytes. |
| `webhookApiKey` | `apiKey` | The webhook signer name in LiveKit’s `webhook.apiKey`. |
| `webhookSecretFile` | the API secret | File name of the secret LiveKit signs webhooks with. LiveKit signs with the API key pair, so omit it unless your deployment separates them. At least 32 bytes. |
| `turnHost` | required | TURN host advertised through XEP-0215 for calls bound to this SFU. |
| `turnTlsPort`, `turnUdpPort` | 443, 3478 | TURN ports advertised. |
| `turnSharedSecretFile` | required | File name of the TURN REST shared secret (coturn `static-auth-secret`). |
| `tokenTtlSeconds` | 600 | Join-token lifetime, 30 to 3600 seconds. The tenant's outer `calls.tokenTtlSeconds` can only shorten this. |
| `turnTtlSeconds` | 3600 | TURN credential lifetime, 1 to 86400 seconds. |

The example's `turnUdpPort` is 30479 to match the public coturn UDP NodePort
in the chart example below.

The manifest never carries a secret. Each `*File` is a plain file name (no `/`,
no `..`) read from `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/`, the directory
layout of [tenant-extension-config.md](tenant-extension-config.md) and
[tenant-push-credentials.md](tenant-push-credentials.md); a link that leaves
the tenant's directory is refused, so a manifest cannot name another tenant's
secret:

```
/var/run/tenant-secrets/
  a.example/
    livekit-api-secret
    livekit-webhook-secret
    livekit-turn-secret
```

TURN is required because the SFU configuration mints XEP-0215 credentials from
it; there is no fallback to the shared TURN service, which would hand the tenant
credentials for another tenant's relay.

The 3600-second join-token maximum is Waddle's existing cap. Self-hosted
LiveKit v1.13.11 sets no stricter maximum for these tokens.
See the [LiveKit token verifier](https://github.com/livekit/protocol/blob/46332a036e25/auth/verifier.go#L60-L79).

Waddle chose the 86400-second maximum for dedicated SFUs to match LiveKit's
24-hour cap on its embedded TURN setting, `turn.ttl_seconds` (chart value
`livekit.turn.ttl_seconds`). Waddle applies its own cap to the coturn REST
credentials it mints. Configure the embedded TURN lifetime separately where
it is still used.
See [LiveKit's `ClampTURNTTLSeconds`](https://github.com/livekit/livekit/blob/v1.13.11/pkg/config/config.go#L886-L910).

Match the tenant's `turnTtlSeconds` to the chart's `coturn.ttlSeconds` so
Waddle and LiveKit mint TURN credentials with the same lifetime.

### Stand up a dedicated SFU from the chart

Use the `livekit-sfu` chart from the Waddle OCI registry. Chart **0.8.0**
contains these components (also listed in its `Chart.yaml` annotations):

| Component | Version in 0.8.0 | Companion ticket |
| --- | --- | --- |
| LiveKit SFU | v1.14.1 | included |
| coturn | 4.19.2, off by default | #1447 |
| SFU store (Valkey with Sentinel) | 9.2.2, off by default | #1534, #1535 |
| Recorder (LiveKit Egress) | not included | #1564 |
| Captioning worker | not included | #1524 |

Each companion has its own `enabled` value once it is added. With
`store.enabled`, the SFU keeps its rooms in its own store, which is never shared.
Calls do not need it: the recorder will. It protects against a store restart,
not the loss of a node ([how it works](../../infrastructure/waddle.cloud/charts/livekit-sfu/README.md#store)).

Provide the cluster, DNS, certificates, Gateway/routes and R2 bucket
separately. The chart installs a
[Cilium policy for each release](../../infrastructure/waddle.cloud/docs/livekit-network-policy.md)
by default. On a cluster without Cilium, install equivalent isolation before
setting `networkPolicy.enabled=false` for an embedded TURN release.
Set `coturn.enabled: true` for a dedicated Waddle tenant to accept the TURN
REST credentials Waddle advertises through XEP-0215. Coturn requires Cilium
and `networkPolicy.enabled: true`.

Choose a unique release name, for example `tenant-a`, and reserve the public
hostnames, certificates and media NodePorts before installing it. Where
embedded TURN is used, also reserve a separate relay range with
`livekit.turn.relay_range_start` and `livekit.turn.relay_range_end`.
NodePorts must be unique across the cluster. Use separate allocations, API
keys and TURN secrets for each release. Resource names use the release name.
The main Service, Deployment, ConfigMap and ServiceAccount are `tenant-a`.
The media Service is `tenant-a-rtc`. The TURN Services are `tenant-a-turn`
and `tenant-a-turn-udp`. Both select pods from the `tenant-a-turn` Deployment
when coturn is enabled. The API-key Secret is `tenant-a-api-keys` if the chart
creates it. The release name must start with a letter and be a DNS label of
at most 53 characters. It must not end in `-rtc`, `-turn`, `-turn-udp`,
`-store`, `-store-sentinel` or `-store-connection`.
Do not name a release `default` when creating its ServiceAccount.

Use the following example for `tenant-a-values.yaml`. Replace the example
addresses and arrange the Secrets in the release namespace before installing.
The API-key Secret's `keys.yaml` maps LiveKit key IDs to secrets, including
the room-token and webhook signer pairs. The TURN TLS Secret contains
`tls.crt` and `tls.key`. The `tenant-a-turn-auth` Secret contains the Waddle
tenant's TURN secret under the `shared-secret` key.

```yaml
signaling:
  host: livekit.a.example
  tlsSecretName: sfu-a-tls
apiKeys:
  existingSecret: tenant-a-api-keys
webhook:
  enabled: true
  apiKey: webhook-a
  urls:
    - https://waddle.example/api/v1/livekit/webhook
livekit:
  rtc:
    tcp_port: 30883
    udp_port: 30884
nodePorts:
  rtc:
    tcp: 30883
    udp: 30884
turn:
  secretName: turn-a-tls
coturn:
  enabled: true
  host: turn.a.example
  tlsPort: 443
  udpPort: 30479
  nodePort: 30479
  peerIP: 192.0.2.17
  ttlSeconds: 7200
  auth:
    existingSecret: tenant-a-turn-auth
```

```sh
helm upgrade --install tenant-a oci://ghcr.io/waddle-social/waddle/charts/livekit-sfu \
  --version 0.8.0 --namespace livekit --create-namespace -f tenant-a-values.yaml
```

Pass the values file on every upgrade too, or use `--reset-then-reuse-values`.
Avoid `--reuse-values`: it leaves out the defaults of values that a new chart
version adds. An upgrade from 0.6.0 with it still works while coturn is off.
Turning coturn on needs those defaults, and so does an upgrade from an earlier
version.

The [chart README](../../infrastructure/waddle.cloud/charts/livekit-sfu/README.md)
describes the digest-pinned image, the startup, readiness and liveness probes
and their defaults, and how to roll a release back.

Configure an HTTPS listener and WebSocket route to `tenant-a:7880` and
provision a certificate for the public host. The server also reaches the
admin API through this route. You can record the route's host and certificate
Secret in the optional `signaling.host` and `signaling.tlsSecretName` values.
The chart copies each value you set to the corresponding
`waddle.social/signaling-host` or `waddle.social/signaling-tls-secret`
annotation on the main Service. Route TURN TLS through a TLS passthrough
listener for `coturn.host` to `tenant-a-turn:443`. Publish the DNS records
for signaling and TURN and make the configured NodePorts reachable.
Use the IPv4 address in this release's advertised UDP media candidate as
`coturn.peerIP`. An SFU rollout or node drain can end active calls.

Set `calls.sfu` using the release values and credentials.

| Manifest field | Release value or output |
| --- | --- |
| `wsUrl` | `wss://` followed by the public host of the WebSocket route you configure (`wss://livekit.a.example`). |
| `apiKey` | Room-token key ID in `keys.yaml` (for example `APIa1b2c3`). |
| `apiSecretFile` | Tenant secret file `livekit-api-secret`, containing the secret for that ID, not the entire `keys.yaml`. |
| `webhookApiKey` | `webhook.apiKey` (`webhook-a`). |
| `webhookSecretFile` | Tenant secret file `livekit-webhook-secret`, containing the secret for `webhook.apiKey` (`webhook-a`). Omit only if the same pair signs room tokens and webhooks. |
| `turnHost` | `coturn.host` (`turn.a.example`). |
| `turnTlsPort` | `coturn.tlsPort` (443). |
| `turnUdpPort` | `coturn.udpPort` (30479), equal to `coturn.nodePort`. |
| `turnSharedSecretFile` | Tenant file `livekit-turn-secret` containing the same bytes as the `coturn.auth.secretKey` entry in `coturn.auth.existingSecret`. |
| `turnTtlSeconds` | `coturn.ttlSeconds` (7200). |

Install the matching secret files in the tenant's server-side secret directory
or use the operator's `spec.secretRef` as described below. Do not put secret
contents, the TLS private key, or the SFU's pod mount paths in the manifest.

Before enabling the tenant's calls, verify that the SFU can reach the
coturn relay address and that web and Android clients can use TURN from
a restricted network.

### Operator-managed tenants (`WaddleTenant.spec.calls`)

On a cluster the manifest is rendered by the operator from the `WaddleTenant`.
`spec.calls` has the same shape as the manifest `calls` block (including
`sfu` and every [call setting](#call-settings)) and is projected into it
unchanged; a tenant without `spec.calls` gets no
`calls` block, so calls stay on with no limit of its own, on the shared SFU.

```yaml
apiVersion: waddle.social/v1alpha1
kind: WaddleTenant
spec:
  tenantId: a.example
  calls:
    maxConcurrentRooms: 10
    tokenTtlSeconds: 300
    sfu:
      wsUrl: wss://livekit.a.example
      apiKey: APIa1b2c3
      apiSecretFile: livekit-api-secret
      turnHost: turn.a.example
      turnTlsPort: 443
      turnUdpPort: 30479
      turnSharedSecretFile: livekit-turn-secret
      tokenTtlSeconds: 600
      turnTtlSeconds: 7200
```

The CRD rejects, in the API server and again in the operator, every value the
server would refuse: `maxConcurrentRooms` below 1, `maxParticipantsPerRoom`
below 2, `tokenTtlSeconds` outside 30 to 3600, a `wsUrl` that is not `wss://`,
a blank `apiKey` or `turnHost`, and a `*File` that is not a plain file name. A
CRD value the operator refuses is reported as the tenant spec being invalid
(`InvalidCalls`) and is never written to the manifest, so one bad tenant cannot
make the server refuse the whole tenants reload. `turnTlsPort` and
`turnUdpPort` must be 1 to 65535. Within `sfu`, `tokenTtlSeconds` must be 30
to 3600 and `turnTtlSeconds` must be 1 to 86400.

As for `spec.push`, the manifest carries file names only. Put
`livekit-api-secret`, and the other files `spec.calls.sfu` names, in a
Kubernetes Secret of the tenant's namespace and reference it with
`spec.secretRef`; the operator mounts it as the tenant's directory of the
server's `WADDLE_TENANT_SECRETS_DIR`
(`/etc/waddle/tenant-secrets/<tenantId>/`), as described in
[tenant-push-credentials.md](tenant-push-credentials.md#on-a-cluster-waddletenantspecsecretref):

```yaml
spec:
  secretRef:
    name: a-example-secrets
```

```sh
kubectl -n waddle-next create secret generic a-example-secrets \
  --from-literal=livekit-api-secret="$(openssl rand -hex 32)" \
  --from-literal=livekit-webhook-secret="$(openssl rand -hex 32)" \
  --from-literal=livekit-turn-secret="$(openssl rand -hex 32)"
```

(Use the values your tenant's `livekit-server` and coturn are configured with;
the commands above only show the key names.) The `*File` names in `spec.calls.sfu`
must be keys of the Secret: the operator reports `SecretsReady=False`
(`SecretKeysMissing`) on the tenant when one is not. To rotate, update the
Secret and wait for the mounted files to refresh and the full tenant resync,
as described in the Rollout section below.

### What runs on the dedicated SFU

For a tenant with `calls.sfu`, everything about a call is on its SFU: the join
token (`iss` is the tenant's `apiKey`, the URL in the token is its `wsUrl`), the
TURN credentials, the registry the room and participant limits count, the
teardown and the ghost reconciliation. Every consumer holds one router that
sends a call to the SFU of the tenant its room belongs to (the rule the room
limit uses: a MUC room on `muc.<tenant domain>`, a 1:1 call by its initiator's
domain), and TURN credentials to the SFU of the requester's account. An
accepted call is bound durably to its provider in the owning tenant database;
later tokens, provider observations and teardown use that binding instead of
the current manifest. `calls.enabled`,
the limits and `tokenTtlSeconds` apply as before. The shared
`LIVEKIT_TOKEN_TTL_SECONDS` and `LIVEKIT_TURN_TTL_SECONDS` do not apply to a
dedicated SFU. Its own lifetimes default to 600 s and 3600 s, respectively.
Changing either lifetime at the same endpoint affects newly minted credentials
without replacing the provider or its registry. Existing credentials keep their
original expiry. The shared `LIVEKIT_*` configuration serves only tenants
without `calls.sfu`.

The tenant database schema v11 stores the optional lifetimes on durable SFU
providers so draining calls keep their SFU's configuration through restart.
The v10 to v11 migration leaves existing rows unset, preserving the defaults.
Take a consistent backup before upgrading; older binaries cannot open a
migrated tenant database.

### Invalid configuration

A `sfu` block that is invalid disables only its tenant (reason `invalid_calls`
on `xmpp.tenancy.manifest.rejected`; the warning names the field): a `wsUrl`
that is not `wss://`, an empty `apiKey` or `turnHost`, a file name with a path,
a missing, unreadable, empty or (for the API and webhook secrets) shorter than
32-byte secret file, or no `WADDLE_TENANT_SECRETS_DIR`. An unknown field makes
the manifest unparseable. The tenant is never served from the shared SFU in
their place.

### Rollout

1. Install the tenant's LiveKit and coturn release. Use the
   [dedicated chart setup](#stand-up-a-dedicated-sfu-from-the-chart).
2. Write the secret files under `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/`
   (for example from a Kubernetes Secret mounted there).
3. Point the SFU's webhook at the server (below).
4. Add `calls.sfu` to the manifest. Existing durably bound calls remain on the
   shared SFU; new calls use the dedicated SFU.

The server reads the secret files on manifest changes and checks valid credential
rotations during full tenant resyncs. A reload that retains the same LiveKit URL
keeps the running SFU and its registry, including issued/revoked credentials;
new API, webhook and TURN credentials become active together when the validated
routing table is published. On a cluster, update the Secret named by
`spec.secretRef` and wait for kubelet to refresh the mounted files and the
server's next full resync. For coturn, coordinate the same TURN secret change
with the chart pods during a maintenance window. See the
[chart's coturn instructions](../../infrastructure/waddle.cloud/charts/livekit-sfu/README.md#coturn).
A manifest that stops being valid still follows the manifest rejection path.
Changing the LiveKit URL creates a different media provider. The previous
provider stops accepting new call bindings and drains its incumbents.
Setting `calls.enabled=false` also stops new bindings. Existing
bound calls may obtain credentials until the drain deadline. The deployment
sets `WADDLE_SFU_DRAIN_MAX_SECS` (default 3600 seconds, nonnegative); a deadline
is persisted when a provider stops accepting, so polling or restart does not
extend it. At expiry the drain worker requests termination on the bound SFU,
persists `sfu_drained` after the provider confirms termination, and retains the
binding for retry when the provider response is uncertain.

Each call's provider operation is reserved durably before the request is sent.
Provider requests run outside database write transactions; an unavailable
provider does not hold the tenant's writer or another tenant's drain loop.
Uncertain operations retain their reservation, with a conservative settlement
interval and per-binding retry backoff. Do not shorten the provider settlement
contract by redirecting a retained endpoint to unrelated media.
When the operation targets an exact participant identity, that identity's
admission remains fenced until the operation is settled; unrelated identities
may still join the incumbent call. Room-wide removal, forced drain and
unscoped provider operations continue to fence the whole binding. An
admission without a proven participant scope is conservatively refused while
any reservation is live. Terminal transitions cannot pass an outstanding
reservation.

In a MUC with an outstanding terminal advertisement sweep, the room owner
finishes that sweep before accepting the next Muji preparing or active-content
presence. If cleanup is still held by another owner, or the incumbent ends
while a new participant prepares, restart the XEP-0272 preparation sequence.
A successor Jingle request never performs the old sweep or receives a token
without its current occupant's active Muji advertisement.
Dormant-room terminal sweeps remain durable until an owner can prove cleanup;
deferred moderation authorization checks likewise wait for authoritative room
state and the binding's own provider. They evict non-occupants or confirm
the current voice-derived permissions of seated occupants; a failed grant
update remains queued instead of losing the revocation. Neither can consume the entire tenant
teardown batch. The background queue reserves separate capacity for ordinary
teardown and deferred room work, lends unused capacity to either class, and
rotates deferred jobs by their next eligible time. A room owner can still
claim its own exact sweep before fresh preparation, without waiting behind
the background queue.

If the previous provider has been **permanently destroyed**, and the operator
has confirmed that it cannot serve media or execute outstanding admin requests,
set `WADDLE_CONFIRMED_DESTROYED_CALL_BINDINGS` to the exact comma-separated
binding UUIDs from the drain logs. This is an explicit deployment-level
attestation, not an automatic timeout policy. Only due/ending bindings on a
draining provider are eligible; a new binding has a distinct UUID. Remove the
setting once those bindings are terminal. Do not use it for temporary outages.

Retain the old dedicated provider's secret files under its tenant's secret
directory until its calls have drained. Give replacement credentials distinct
file names if both providers are running. When replacing or removing the
deployment-wide shared SFU across a restart, also set
`WADDLE_RETAINED_SHARED_SFUS_FILE` to an absolute path to a deployment-managed
JSON array of previous SFU descriptors. Example contents (file names, not
secrets):

```json
[
  {
    "wsUrl": "wss://old-livekit.example",
    "apiKey": "APIold",
    "apiSecretFile": "old-api-secret",
    "webhookApiKey": "old-webhook-key",
    "webhookSecretFile": "old-webhook-secret",
    "turnHost": "old-turn.example",
    "turnSharedSecretFile": "old-turn-secret"
  }
]
```

The referenced files are read from `shared/` beside this JSON file. These
descriptors are deployment-only, not tenant-controlled, and never accept new
bindings. If a previously bound endpoint cannot be restored, the server refuses
that call rather than routing it to a different provider. A retained shared
provider only serves the calls bound to it; with no current shared provider,
the tenants without `calls.sfu` offer no calls.

Provider selection uses the durable accepting-provider row, but the current
manifest format does not supply a monotonic cross-replica configuration
generation. Keep replica manifests consistent during rollout. A server
starting with an endpoint already recorded as draining or retired does not
silently reactivate it: to deliberately re-enable that endpoint after a full
outage, first start with the previous disabled/replacement selection and then
publish the re-enable as a live accepted manifest transition. A replica
starting from stale disabled configuration may conservatively drain an
accepting provider; do not start replicas with superseded manifests.

#### Rolling back the shared SFU URL

`LIVEKIT_WS_URL` and the other shared-provider environment values are read at
process startup, not live-reloaded. Changing the URL back to a previously
draining or retired shared endpoint by restarting pods alone does **not**
make it accepting again. From a process's initial snapshot, intentional URL
rollback is indistinguishable from a stale replica; bypassing this guard would
allow an older pod to undo the durable provider selection.

For a planned shared endpoint rollback:

1. Disable calls for **all affected shared-provider tenants** in a coordinated
   manifest update (for operator-managed manifests, update their `WaddleTenant`
   resources rather than editing generated files). Preserve their other
   policy values. Wait until all replicas have observed the disabled state.
   This temporarily refuses fresh calls; already bound calls drain on their
   own providers under the ordinary deadline rules.
2. Keep the provider being displaced available along with its original
   credentials. Deploy every replica with the intended previous shared SFU's
   `LIVEKIT_WS_URL` and matching `LIVEKIT_*` values, plus a retained shared
   descriptor and credential files for the displaced endpoint if its bound
   calls have not drained. The affected tenants must still be disabled at
   startup. Do not substitute credentials or a new provider at an old URL
   whose physical provider still owes outstanding room operations.
3. Once no replica with the superseded shared configuration remains, restore
   the affected tenants' recorded `calls.enabled` policy **while the new
   processes are running**. Each accepted disabled→enabled transition can
   reactivate the intended provider's durable row. Check new calls on that
   SFU and ongoing drains on the displaced one. Keep the retained descriptor
   and credentials until its bindings have settled.

This procedure is intentionally per affected tenant (it may be performed as
one coordinated manifest update); there is no deployment-wide bypass or
operator flag to re-accept an old endpoint at startup. Dedicated tenants on
independent providers need not be disabled for this shared URL rollback.

The call binding ID is present in server-issued LiveKit participant attributes,
so stale media observations cannot be attributed to a successor binding. LiveKit
itself does not consult the server's revocation registry when a bearer token
connects: a previously issued token can still attempt physical media reconnection
until its provider-enforced expiry. Do not treat termination confirmation as
retroactive revocation of all prior bearer tokens.

### Webhook configuration

The dedicated SFU posts to the same endpoint as the shared one,
`/api/v1/livekit/webhook`, signed with its own key. In its Helm values:

```yaml
apiKeys:
  existingSecret: tenant-a-api-keys
webhook:
  enabled: true
  apiKey: webhook-a
  urls:
    - http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook
```

The referenced Secret must contain the signing pair in `keys.yaml`.
If `webhookSecretFile` is set, it must hold the secret of the key named by
`webhook.apiKey`.

Use the in-cluster Service URL whenever the SFU runs in the server's cluster.
A delivery to the public hostname comes through the gateway and is
rate-limited per source address, even when it is sent from inside the
cluster. An SFU outside the cluster has to use the public hostname; give each
such SFU its own egress address, because SFUs behind one address share one
allowance. When it is throttled, LiveKit logs `failed to send webhook` with
status 429 and the server counts `outcome="rate_limited"`. See
[Webhook routing](#webhook-routing) for the limits.

## Webhook routing

All SFUs deliver to `/api/v1/livekit/webhook`. The server reads the issuer
(`iss`) from the authorization JWT to select one SFU. It verifies the
signature, time window and hash of the raw body before decoding the body or
looking up any call. Missing or invalid credentials return HTTP 401.
Unknown issuers count as `unknown_key`. A valid signature with invalid event
JSON returns HTTP 400 and counts as `decode_failed`.

**Before upgrading**, set `LIVEKIT_WEBHOOK_KEY` and `LIVEKIT_WEBHOOK_SECRET`
on the server when the shared SFU signs webhooks with a separate key pair.
The GitOps ExternalSecret reads both from Infisical. Wait for it to sync
before starting the new server. For a dedicated or retained provider, set
`webhookApiKey` and `webhookSecretFile` to match the signer configured in
LiveKit. Otherwise the room API key pair is the default. Install the updated
tenant CRD before setting `webhookApiKey` on a WaddleTenant.

Key names must be unique across SFUs. Current and retained shared SFUs
reserve their names. Duplicate shared names fail configuration. An existing
dedicated provider keeps its names on reload. A new provider claiming one of
those names is refused. When multiple new dedicated providers claim the same
name, all conflicting manifests are rejected. Give a replacement endpoint
fresh names before switching. Draining providers remain eligible while bound
calls exist. The resolver rechecks the names before publishing any recovered
provider or new routing table. If a cold restart finds a conflicting name,
the already accepted provider keeps the name and the conflicting historical
provider stays unavailable. Restore distinct signing names before retrying
recovery.

A dedicated SFU can report only rooms within its own tenant scope. For
shared SFUs the authenticated room names the tenant. Room and participant
events use `room.name`, recorder events use `egressInfo.roomName`, and
ingress events use `ingressInfo.roomName`. A room JID belongs to the tenant
running its configured MUC service. A direct call belongs to the tenant of
the initiating account. A roomless event is acknowledged with HTTP 200 and
counted as `no_room` without opening any ledger.

Call lifecycle changes require the exact live binding, including during a
drain. Recorder and ingress notifications can arrive after room closure.
The server records these in the tenant ledger only if the signing provider
has carried that room. Such notifications cannot change a live call.
A foreign room returns HTTP 401 and counts as `foreign_room`. A
participant event must also carry the bound call's incarnation ID. A
temporary binding or ledger failure after authentication returns HTTP 503
so LiveKit can retry. The server never creates a call from a webhook.

The webhook router limits deliveries before it looks up a signing key or
resolves a tenant. The per-second limits are decided from request headers
alone. A delivery from outside that passes them then has its body read (at
most 64 KiB, within 2 seconds) and waits up to 250 ms for a slot. Which limits
apply depends on how the delivery arrived:

| Delivery | Limits | Over the limit |
|---|---|---|
| Sent straight to the in-cluster Service (the shared SFU, and a dedicated SFU in the cluster) | 512 started per second and 32 in progress, shared by all such deliveries | `429`, counted as `retryable_failure` |
| Forwarded by the gateway (a dedicated SFU posting to the public hostname, and anything else from outside) | Per source address: 50 per second, burst 100. All sources together: 256 started per second and 32 in progress. The body must arrive within 2 seconds and fit in 64 KiB | `429`, counted as `rate_limited`, also for a late body. A body over 64 KiB gets `413`, counted as `decode_failed` |

A flood from outside therefore cannot use up the budget the shared SFU's
deliveries run on. These are capacity bounds, not authenticated tenant quotas.
LiveKit retries a `429` up to four times over 15 seconds, then drops the event.
The classification, its trust assumption and the derivation of the numbers are
in [LiveKit webhook delivery](../../infrastructure/waddle.cloud/docs/livekit-webhooks.md#rate-limits).

Each tenant keeps its own delivery ledger (`webhook_deliveries`, in the tenant's
own database, rows keyed by tenant). A delivery is deduplicated against its own
tenant's ledger only, so two tenants may receive the same LiveKit event id and
each processes its own. There is no process-wide ledger.

Without durable bindings, the sender must match the provider currently
serving the room. A shared SFU's delivery for an unknown tenant is counted
as `unknown_tenant` and acknowledged without effects in this mode. Durable
mode refuses unbound calls with HTTP 401.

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
| `waddle.call.webhook.events` | counter | `event`, `outcome`, `sfu` | LiveKit deliveries by routed tenant. Probe rooms, verification failures, `rate_limited` and `unknown_tenant` use `tenant="unknown"`. |
| `waddle.call.rooms.active` | gauge | none | Rooms of the tenant with a registered participant, as this replica sees them. |
| `waddle.call.participants.active` | gauge | `media_access` | Participants in those rooms: `publisher` may publish media, `viewer` only receives it. |
| `waddle.call.active.snapshot_time` | gauge | none | Unix time of the last complete active-call snapshot; no `tenant`. |

The two active gauges are sampled every 15 s from the in-process SFU registry,
attributing each call to a tenant by the rule the room limit uses. Every served
tenant is published on every sample, zeros included, so an idle tenant reads 0
rather than no data. `waddle.call.participants.active` publishes both
`media_access` values for every tenant on every sample.

**Take the maximum across replicas, never the sum.** Every replica reconciles
its registry with the SFU every 60 s and registers each room and participant
it finds there, whichever replica admitted them. After one pass each replica
reports the whole roster, so a sum over replicas is about the true count
times the number of replicas. A replica that has just started, or just
admitted someone, can briefly differ from the others; the maximum is the
fullest view. The participants of a tenant, by kind:

```promql
max by (tenant, media_access) (waddle_call_participants_active)
```

Add the two kinds for everyone in the tenant's calls:

```promql
sum by (tenant) (max by (tenant, media_access) (waddle_call_participants_active))
```

The same holds for rooms: `max by (tenant) (waddle_call_rooms_active)`. A
registered participant is one a replica has given a token or has seen on the
SFU, so someone with a token who has not connected yet is counted until the
reconciliation removes them.

A replica knows a participant's media access from the token it minted, from a
grant it pushed itself once the SFU accepted it, and from the SFU's own
participant list, which it reads at each reconciliation pass. A voice change made through another
replica therefore shows on this one after its next pass, not at once. A
participant the replica has registered but knows none of these about counts
as `publisher`, the kind that costs the SFU more. Reading the SFU's list
relies on the `permission` object LiveKit returns from `ListParticipants`;
this has not been tested against a running SFU, so confirm on your deployment
that a known viewer moves to the `viewer` series on a replica that did not
mint their token.

The gauges exist only where an SFU is configured.
Compare `waddle.call.rooms.active` with `maxConcurrentRooms` to see roughly how
close a tenant is to its limit; the limit itself is counted in the tenant's
database, not from this gauge.

Startup zero-registers only the `tenant="unknown"` series of the setup and
webhook counters: the served set is published after startup and changes with
manifest reloads, so a tenant's own series appears with its first call. The
reliability alerts (`CallSetupFailureRate`, `LiveKitWebhookRejections`,
`LiveKitWebhookRateLimited`, `LiveKitWebhookSilent`) sum across `tenant` and remain deployment-wide; break
them down by `tenant` when one fires. Per-tenant quota alerting is a follow-up:
`sum by (tenant) (increase(waddle_call_setup_failed_total{reason="calls_quota_exceeded"}[1h]))`
is the query to build it on once an operator picks a threshold.

## SFU companion probes

The supported minimum is LiveKit server **v1.13.11** and LiveKit Egress
**v1.15.0**. Newer versions are allowed on a best-effort basis. This applies to
both the shared SFU and every dedicated SFU.
LiveKit's admin API does not expose the server version, so the server does
not check the minimum versions. [LiveKit protocol revision](https://github.com/livekit/livekit/blob/v1.13.11/go.mod)

Raising a minimum or adding a requirement requires 60 days' notice, starting
when the chart that meets it is published (less for a security release).
Enforcement of the deadline, the no-grace rule for new dedicated SFUs, and
durable history of prior readiness are #3331. A companion that was ready and
later fails never shuts down calls.

Each server replica sweeps the shared SFU and each configured dedicated SFU
at startup, after a manifest publication, and 60 seconds after the last
completed sweep. The recorder check has a five-second deadline.
The captions check runs on the first sweep for an SFU configuration,
including after credential rotation, then on the first sweep at least five
minutes after the last captions check. Other sweeps keep the latest captions
result. At most 16 SFUs are checked at once. If the manifest changes, the
server lets active probes clean up and discards the superseded results.

Set `WADDLE_CAPTION_WORKER_NAME` to the configured captioning agent name
on every replica until #1524 fixes the name.

The server reports the following states, with a short reason:

| State | Meaning |
| --- | --- |
| `ready` | The probe verified the requirement. |
| `missing` | The requirement is unverified. See the reason for details. |
| `failing` | A probe failed, including a timeout. |

### What each probe checks

- **Recorder** reports `missing` until #3642 proves readiness with a short
  recording to the configured storage target. `ListEgress` only reads the
  SFU's store. [LiveKit Egress listing](https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/ioservice.go#L153-L180),
  [Recorder and storage probe](https://github.com/waddle-social/waddle/issues/3642)
- **Captions** reports `missing` when the worker name is unset. LiveKit
  lists dispatches by room, so the probe creates an isolated room and
  dispatches the configured worker using `CreateDispatch`. It polls
  `ListParticipants` for up to 15 seconds, with 500 milliseconds between
  requests. It reports `ready` when an agent with the configured name has
  joined, and `failing`
  on an RPC error or if the wait expires. LiveKit stamps the worker's name
  on its participant, so an unnamed agent cannot satisfy the check.
  [LiveKit dispatch service](https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/agent_dispatch_service.go#L52-L89),
  [LiveKit worker assignment](https://github.com/livekit/livekit/blob/v1.13.11/pkg/agent/worker.go#L407-L423)

Caption probe rooms use the reserved `waddle-probe-~` prefix and a random
UUID. They have a 30-second empty timeout. Their webhooks are acknowledged
before call processing and counted with `outcome="probe_room"`. The server
attempts to delete the room on success, error, and timeout. Each active captions
probe also lists rooms on that SFU and attempts to delete up to four probe
rooms older than two minutes. Cleanup failures are logged. Room creation,
dispatch, room listing, and each deletion have a five-second deadline.
Readiness covers the worker's ability to join a room.

### Status, metrics and discovery

The server includes `companions` in its existing in-cluster admin
`GET /tenants` response, alongside the served tenant IDs. The operator copies
the relevant observation to `WaddleTenant.status.sfuCompanions`, including
`sfu` (`shared` or `dedicated`) and the `recorder` and `captions`
objects (each with `state` and `reason`). A shared observation is copied to
all tenants assigned the shared SFU; a dedicated configuration never
inherits the shared observation. A report that confirms no SFU clears the
field. If the server has not reported yet or cannot be reached, the operator
keeps the last known observation. A normally reconciled Ready tenant is polled
at least on its five-minute requeue. Companion status is not tenant lifecycle
readiness.

The three one-hot gauges `waddle.call.companion.ready`, `.missing` and
`.failing` publish one or zero for each `tenant`, `sfu`, `companion` tuple.
The fourth, `waddle.call.companion.failed_after_ready`, stays one while a
previously verified companion is not ready and returns to zero on recovery.
History is process-local until #3331. The shared SFU uses
`tenant="unknown", sfu="shared"`; a dedicated SFU uses the bounded tenant
label and `sfu="dedicated"`. Dedicated tenants beyond the label budget share
`unknown`, whose gauges reflect the worst state and any regression. No URL,
worker name, API credential or reason is a metric label. Each sweep records
`waddle.call.companion.snapshot_time` last for the observed `tenant`, `sfu`
pairs. The exporter can retain values for a retired pair, but its snapshot
time stops advancing. `SfuCompanionFailingAfterReady` requires ten continuous
minutes of regression with a matching snapshot at most five minutes old.

Recording (#1565) and caption commands (#3346) must call
`SfuService::companion_ready(tenant, Companion::Recorder)` or
`SfuService::companion_ready(tenant, Companion::Captions)` when listing commands
and when starting work on the current SFU, in addition to checking feature
policy. For discovery, use the tenant whose call service is being queried.
For an existing call, use its owner's policy and follow its bound SFU under
ADR-0023, not the visitor's home SFU. The current-tenant query is not a
readiness check for a call on a draining SFU; those SFUs are not probed here.

The query returns false when no SFU is available. Recovery restores command
availability without a restart. The query does not affect `SfuService::serves_calls`
or any active call. Storage-target probing (#3642) and terminating a
recording on recorder failure (#3643) are separate work.

# Durable call-to-SFU binding (#3302)

The owning tenant is selected from the canonical call ID, not a participant's
home. A call incarnation and its SFU identity must be durable before a token is
published; later removal, reconciliation, and teardown use the same identity,
not the tenant's current manifest. This implements decision 7 in ADR-0023 and
provides the transaction boundary for #1569.

## Plan

1. Define tenant-local SFU generation descriptors and call incarnation bindings.
   Bind a call only once under the tenant write transaction, retain the old
   binding for delayed actions, and compare-and-set by incarnation on end.
   Store only non-secret provider descriptors and validated secret references.
2. Preserve a running LiveKit registry across same-endpoint credential
   rotation; replacement of the endpoint is a separate SFU incarnation.
3. Route admitted operations using the authoritative durable binding. Rehydrate
   retained providers before serving calls; never route an unavailable old
   provider's bound call to a new provider. Fence reconciliation and teardown
   against reuse of the call name. Bind only after authorization, not on an
   unvalidated stanza or a provider report.
4. Durably mark retired providers draining, retain their credential references,
   and terminate remaining calls after a configurable deadline with a reason.
   Reconcile provider-confirmed termination and retry failed actions without
   releasing the binding early. Credential references must remain available
   through drain; no raw secret belongs in the tenant database.
5. Verify rotation, change, removal, disable, restart recovery, call-name reuse,
   and rollback through the public storage and routing seams.

## Production transition boundaries

The tenant DB schema stores provider descriptors and call incarnations. The
caller-owned transaction API is the binding transition boundary for #1569.
The durable bindings and binding-aware teardown columns land in schema v6
via the atomic v5→v6 migration, preserving existing teardown rows and the
shipped v3→v4 inbox and v4→v5 PubSub steps. It applies when a tenant file is
opened; no additional owner Job is needed. Development databases built from
earlier unmerged revisions of this draft must be recreated before testing
the final migration.
Production startup enables strict binding-only routing, selects each served
tenant's accepting provider on its own database, and rehydrates active
bindings and retained providers before admitting call traffic. Missing
historical credentials reserve an unavailable route, not a manifest fallback.
The manager refreshes durable projections across replicas and retains old
provider handles while their bindings remain active. Whole-tenant eviction
or purge detaches the local authority; this is distinct from replacing or
disabling an SFU in a live tenant.

The migration does not adopt media already in progress before strict binding
admission was enabled. Such a call has no exact provider binding or binding
ID in its old token, and its existing teardown rows cannot supply that
identity. This deliberately fails closed rather than guessing a provider or
weakening incarnation checks. The first deployment of this schema requires
draining calls under the old release before switching, stopping old writers,
and taking a consistent v5 backup. The v5 binary refuses v6 files; after
migration, a binary-only downgrade is not supported. See the [tenant calls
operations runbook](../../../docs/operations/tenant-calls.md#upgrade-to-durable-call-bindings-tenant-schema-v6).

The pure Jingle handler validates negotiation and charges its limiter once,
then returns a typed prepared continuation. The WebSocket adapter checks the
owning tenant, authorization and live occupancy before committing a binding or
performing provider preparation. It revalidates the connection and occupancy
around awaits. A final tenant write transaction rechecks the exact active
binding and drain cutoff, runs synchronous token publication under the exact
route and connection guards, and commits before token-bearing stanzas are
returned. Direct invites are published only after commit. Refused initial
requests do not create a binding. A request that created the binding and then
fails before publication, or is answered without a token, ends it as
`cancelled` at once. The write matches only
a binding whose admission marker still equals its start time: every later
admission moves the marker, so another participant's admission or an issued
token is never cancelled. Nobody was in that call, so no Muji sweep is owed and
other occupants' advertisements stand. Any other unjoined binding, such as one
whose process stopped during setup, is left to a conservative provider-absence
reaper.

The tenant's room limit counts a live binding once its room has been observed
on the SFU, or while its admission marker is less than two minutes old
(`RECONCILE_GRACE_SECONDS`, the window in which an unjoined participant keeps a
seat). An older unjoined binding stays live and joinable until the reaper ends
it, but does not hold a slot. Signaling does not check the room limit itself: a
replica's own registry knows neither the other replicas' calls nor which calls
are unjoined. A token withheld after its publication committed (the requester's
role or connection changed, visitors were switched off, or a displaced
session's retirement could not be stored) leaves the binding to the two-minute
rule.

For a reused MUC call name, owner-side terminal cleanup precedes the XEP-0272
preparing and active-content advertisements (Steps 1 and 2). The room actor
rechecks the durable terminal reservation in its mailbox turn, and thread
registration is serialized with completion. Jingle never drives terminal
cleanup after an advertisement; if the incumbent ends during preparation,
restart the Muji sequence. A fresh successor requires the current occupant's
active advertisement, even if a background sweep has already finished before
its Jingle request arrives.
A start that failed before publication is not such a predecessor: it cleared no
advertisement, so a room with no other ended call still takes an initial Jingle
request without one.
The background outbox partitions its bounded batch between ordinary teardown
and deferred room work (exact terminal Muji sweeps and moderation authorization
rechecks), lending unused capacity between classes. Deferred work re-enters
at its next due time, so dormant rooms cannot indefinitely starve provider
teardown or later live-room work. The exact owner can still claim a pending
sweep before fresh preparation without waiting for the periodic queue.
Moderation rechecks include both removed sessions and voice changes. Even
with a loaded provider handle, voice changes retain a recovery obligation
because an asynchronous permission RPC may fail. They
re-derive current room authorization under the identity reservation and
confirm the corresponding provider removal or permission update before
completing the durable obligation; old voice deltas are never replayed.

Issued media tokens carry an immutable binding ID attribute. Provider
observations must name the current exact binding; an authenticated matching
participant observation records the room SID durably. The ordinary finish path
compares both the observed room SID and the monotone admission marker, so
delayed callbacks cannot terminate a successor or race a refreshed admission.
The periodic provider reconciliation repairs missed joined/finished webhooks
with stable attributed room proof and confirmed absence. Durable teardown
intents carry exact binding IDs; the provider operation runs behind an exact
durable operation reservation and never falls back to the current manifest.
Participant removal and retirement reservations record the affected full JID.
Admission with proven disjoint participant identities may pass that quarantine
while admission affecting the reserved identity cannot. Room-wide operations,
forced drain and unscoped provider operations remain binding-wide fences.
Unscoped admissions cannot pass any outstanding token. Any live
provider-operation reservation still fences terminal transitions.
Network I/O does not hold a tenant writer or projection mutex.

### Revoked media credentials

Join tokens for bound calls carry a signed SHA-256 hash of their token ID in
the LiveKit participant attributes. The owning tenant records the hash and
participant identity for each revoked credential that requires ejection. A fresh credential for the
same identity carries its own hash. Revocation records survive restarts and
remain until the binding ends, since a participant can stay connected after
its token expires.

An authenticated join webhook can match a local revocation before the tenant
write commits. It can also match the stored hash after a restart.
A provider occupancy snapshot can match stored hashes when a webhook is
missed. Both observations queue an authorization-revoked removal for the
observed participant SID. The outbox checks that SID on the original SFU.
The fallback occupancy pass runs every 60 seconds, so a missed webhook can
delay detection by up to one interval during healthy operation.

Departure webhooks wait up to two seconds for staged revocation writes. A
timeout or stopped writer asks LiveKit to retry. Redelivery keeps the first
verified delivery as the cutoff for revoked mints. Stanza bounces stage the
write in the background. Revocation writes have their own retry worker.

Tokens minted before this change lack the hash. LiveKit can still accept an
unexpired bearer, and removal is an identity-addressed RPC. A reconnect
between the final SID check and the removal request can race the operation.

### Rejoining a 1:1 call

A client that leaves LiveKit without ending its Jingle session, as a page
reload does, cannot rejoin with the token it held: the departure revoked it.
A 1:1 token is minted only when `session-initiate` or `session-accept` is
forwarded, so the client asks its own server for a new one (#3721):

```xml
<iq type='set' to='example.com' id='r1'>
  <refresh xmlns='urn:waddle:call-token:0' sid='c0123' peer='bob@example.com/web'/>
</iq>
```

The result carries the issued `urn:waddle:transports:livekit:0` transport.
The server reads the durable binding, not the SFU registry, which forgets a
departed party and is empty after a restart. It answers `item-not-found`
unless the session's binding is live, with no termination requested,
admitted both the requester and `peer` under those exact full JIDs, and
still has `peer` in its media. A hang-up does not end the binding until
LiveKit confirms the room is gone, but the peer that hung up has left the
media, so the session cannot be rejoined after it. The
request must come from the connection that owns the requester's resource,
the tenant's calls policy must allow the mint, and each bare JID has its
own refresh budget, sized as the session-terminate one. The new token has its own hash, so the
rejoin is not matched against the revoked one.

The refresh admits the requester and mints in one durable writer command,
as a forwarded `session-accept` publishes its token, so an end, a drain past
its deadline or a removal committed meanwhile on any replica refuses it.

The refresh answers `service-unavailable`, to be retried, while the
requester's previous connection is still in the media. A departure revokes every token minted before
LiveKit observed it, and a lingering connection (a crash, a dropped network,
a duplicate identity evicted on rejoin) is observed after the mint, so a
token minted then would be revoked with it. The server advertises the
namespace with its other call features.

## Call markers

A room shows its other occupants that somebody is in the call (the XEP-0272
`<muji/>` with contents, and the raised hand and mute of `urn:waddle:in-call:0`
beside it) only when the SFU has that occupant in the call. This is the same
for a member and a visitor.

- `<preparing/>` is relayed at once: it claims no media.
- The sender sees its own marker at once. The room holds it from everyone else
  until LiveKit reports that the occupant joined, for the occupancy the token
  was issued to. Then the others see the marker and the room posts that a call
  started.
- Somebody who joins the room meanwhile does not see a held marker.
- A marker held until the occupant leaves the call or the room is dropped, and
  no call was started.
- When LiveKit's report is lost, or reaches a replica that does not hold the
  room, the reconcile pass of the room's replica shows the marker (every 60
  seconds).
- A change to a marker that is already shown is relayed at once.
- A call whose first participant leaves while another's marker is held goes on:
  that marker, once shown, does not post a second start.
- The raised hand and mute go when the marker beside them goes.

## Visitors

An account of another tenant of the same process joins a room's call with the
same Muji request a local member sends, to the mixer of the tenant that owns
the room. Everything on this page applies to it as to a member, with the
owner's policy, limits, token lifetime, SFU and database. Its own tenant is not
asked, so calls may be off there.

- The room must seat the visitor, and must be on the MUC service of the mixer's
  tenant. The answer is the same for a room that does not exist.
- A visitor does not only join a running call: as any occupant of the room, it
  can start one there. That call counts against the owner's limit of
  concurrent rooms, and the visitor against the owner's limit of participants.
  This follows from the limits rule of #3349.
- `calls.visitorsEnabled` of the owner is read when the request arrives,
  again as the token is signed (after the waits for the call and the tenant's
  database writer), and once more before the token is handed out. The refusal
  is `forbidden` with a text. The first one comes before the room is asked for the seat, so an account of
  another tenant that is in no room can tell that visitors are switched off.
- The visitor's own account is charged once for each Jingle request other than
  a hang-up (below), in the same per-account limit as a member's room-call
  requests (60 in 30 seconds), before the request costs the owner a metric, an
  ask of the room or a read. A malformed request is charged too.
- A visitor's `<muji/>` and `urn:waddle:in-call:0` markers are rebuilt from
  what the room can read before it takes them. The room names the extensions
  it lets a visitor send at XEP-0045's `muc#traffic` node.
- With the switch off, a new call marker from a visitor is refused with an
  error presence. A visitor already in the call keeps its place and its marker.
  Once it drops out, it cannot rejoin.
- A `session-terminate` is taken, whatever the switch says, for a session the
  visitor started on this process, for a call it has a place in, or for a room
  that seats it. Any other one is answered `unknown-session`. One that ends
  the visitor's own call is never charged, so the limit keeps nobody in a call.
  Any other one that names a room of the owner, or a session the visitor
  started and has since left, is charged before the room or the call is looked
  up.
- The room must be held by the process the visitor is connected to, as for its
  MUC join.

## Drain operation

A provider replacement/disable writes the first drain deadline; existing
bindings can use that provider until the deadline and new bindings use only
the accepting provider. At a due deadline the durable ending CAS checks the
provider's current draining state and marks the exact binding irreversible for
admission. A short transaction reserves a single provider operation at a time;
the original provider is contacted outside that transaction, and the result is
finalized with an exact reservation CAS. Uncertain provider responses retain
the reservation and ending fence for retry, with conservative settlement delay
and bounded exponential backoff per binding. Each tenant has independent
maintenance scheduling. Confirmed absence commits `sfu_drained` and the
binding-specific room-cleanup outbox intent together. A delayed actor cleanup
requires exact terminal proof and no successor binding. Normal completions
persist `completed`; an abandoned binding can be marked cancelled only after
conservative token-lifetime grace and provider absence, unless its start failed
before publication.

## Live-call administration

Tenant owners and [deployment operators](../../../docs/operations/tenant-calls.md#administering-live-calls)
can list a tenant's live bindings and request the end of
one or all of them. The listing includes the bound SFU ID and type, UTC start
time, and the number of accepted participants still in the call. The rooms
quota shows the number the room limit counts, which includes 1:1 calls and can
be lower than the number of calls listed: a call nobody has joined stops
counting after two minutes. Recording and captioned-call usage are both zero until those
producers are available.

An accepted end request records the termination cause and authenticated
owner account or deployment operator UUID in the tenant database. The first
termination fence wins. The drain worker retries on the original SFU and
records `tenant_owner` or `deployment_operator` after it confirms absence. A successful command response acknowledges the request.
If an SFU drain fenced the binding first, the End command reports that the
call is already ending and the terminal reason remains `sfu_drained`.
Both roles trigger a participant notice after terminal commit.

## Operational constraints

Retained dedicated descriptors contain only tenant-local credential file
names; their old credentials must remain available until drain completes. The
deployment can provide retained shared descriptors in
`WADDLE_RETAINED_SHARED_SFUS_FILE` with credential files under its adjacent
`shared/` directory; no raw secrets belong in the tenant database. The maximum
drain (`WADDLE_SFU_DRAIN_MAX_SECS`) defaults to one hour. Dedicated-only call
discovery without any shared anchor is #3300.

LiveKit room deletion is a name-addressed RPC, not a transactional SID CAS.
The server reserves each bounded action durably against admission and
competing termination. A timed-out provider request remains uncertain: a later
worker may retry only after the documented settlement window (at least 120
seconds, covering the admin JWT validity and request budget with margin), and
the binding is not released by time alone. LiveKit must settle accepted
requests within that window; name-addressed operations have no remote CAS if
it does not. The binding attribute fences server-side provider observations;
it does not make previously issued LiveKit bearer tokens physically revocable
before their provider-enforced expiry. Likewise, projected tenant manifests do
not carry a cross-replica monotonic generation; startup refuses to re-accept a
known non-accepting endpoint merely because a stale replica boots, and an
explicitly observed local accepted configuration transition may reactivate it.
An intentional re-enable of a known retired endpoint while all replicas are
stopped consequently requires a live accepted transition after startup. A
stale disabled replica can conservatively drain the durable accepting row;
deployment rollouts must keep the manifest snapshots consistent until an
authoritative configuration generation is available.

The shared SFU environment configuration is immutable for a running process.
Consequently, rolling `LIVEKIT_WS_URL` back to a previously non-accepting
endpoint requires a coordinated live disabled→enabled manifest transition
after every affected replica has switched to the intended environment. The
rollout must retain credentials for the displaced provider while its bindings
remain alive. The [shared URL rollback
procedure](../../../docs/operations/tenant-calls.md#rolling-back-the-shared-sfu-url)
documents the required sequence; automatic startup reactivation is not a
safe alternative to that transition.

For a permanently destroyed media provider, deployment operators may attest
exact immutable call binding UUIDs using
`WADDLE_CONFIRMED_DESTROYED_CALL_BINDINGS` (comma-separated). Only an already
due/ending binding can be terminalized on that evidence. Confirm permanent
destruction and that the old endpoint cannot execute outstanding requests or
serve media before setting this option. Remove it after the drain settles.
This explicit attestation never applies to a successor binding or converts
transient provider failures to success.

Forced ends of 1:1 calls also deliver a best-effort XEP-0166
`session-terminate`. An administrative end uses `success` and the readable
explanation. An SFU drain uses `expired` and the text `sfu_drained`.
The server sends it to an unambiguous
locally known peer pair when no successor has been admitted. A short
transaction fences synchronous enqueue against a successor admission. The terminal binding
is the durable outcome even if a peer is disconnected, not locally known after
restart, or cannot receive the signaling frame.

## Moderator mute-all

A live room moderator can execute the single-stage XEP-0050 node
`urn:waddle:call:mute-all:0` on the bare room JID. Room command discovery
offers it to moderators during an active room call. Group DMs and 1:1
calls have no mute-all command. A tenant owner needs a live moderator
role in the room. Room access is checked before the server reads the call
binding. Visitors can be muted. Visitor moderator support depends on
co-hosted XEP-0050 command routing, deferred to #3349.

The operation uses one publication snapshot from the SFU bound to the
call. It sets mute on each unmuted voice publication whose signed
binding ID matches the call and whose publisher has no current moderator
role. A voice publication is an audio track from a microphone, or one
that declares no source. Screen share audio is shared content and is
left alone, as are moderators, video and later publications. LiveKit v1.13 drops
muted media at the SFU even if a client keeps sending RTP. Its publisher
signaling lets participants unmute from their own controls. Waddle tests
the control path with an SFU test double. The operation leaves publish
permissions in force, including any voice restrictions.

The owning tenant records the intent against the active binding before
sending the mute RPCs. Each RPC addresses the listed track SID. A missing
publication is skipped. All successful mutes and zero targets produce an
informational note. Partial failure produces a warning note. If every
attempt fails, the command returns an IQ error and retains the audit intent.
Failure to reach the SFU or list publications returns an IQ error before an
intent is recorded. An uncertain mute is never replayed. The server sends
a `muted-by-moderator` notice to each device with an applied mute.

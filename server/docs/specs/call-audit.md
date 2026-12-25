# Tenant call audit trail (#1569)

## Transaction boundary

The audit trail is tenant-local durable data, not telemetry. The tenant that owns
an addressed call owns its records, even when the subject is an account on a
co-hosted tenant. Retention is per tenant: the manifest's
`calls.auditRetentionDays`, else the deployment default (365 days); a value
below the deployment minimum is refused (`docs/operations/tenant-calls.md`). The current persistence substrate is the tenant-local Turso
database (ADR-0022), rather than a second database service.

The store must accept the caller's transaction: a successful transition and its
audit records commit together, and a failed write or rollback exposes neither.
Records are immutable and only retention or tenant purge removes them. The tenant's
[call audit reader](../../../docs/operations/tenant-calls.md#reading-and-exporting-the-call-audit-trail)
selects only call records. Moderation records require separate space permissions
under #2036. A deployment operator's read or export and the corresponding
access record share a transaction. The command releases the page only after
that transaction commits.

The durable call binding is the authority for a logical call incarnation.
The authenticated signaling initiator and the selected provider accompany its
first successful binding transaction; retries of an incumbent do not start
another call. If an unused reservation expires without evidence of media, it
ends as cancelled rather than claiming a participant left. Each terminal
binding CAS includes its audit record, remaining participant departures, and
the existing MUC cleanup outbox obligation.

A token or a process-local SFU registry registration is **not** a media join.
Before releasing a held token, signaling records the typed subject, full
identity and occupancy generation in the binding's owning database.
An authenticated provider observation of that exact binding and participant
SID then accepts a durable join or leave and appends its record in the
same transaction. A same-SID retry cannot duplicate a transition; a stale
binding or prior participant SID cannot end its successor. A provider receipt
with an unseen SID but no usable ordering proof preserves the existing
SID-fenced projection while retaining a pending receipt. A matching
authenticated leave can settle the exact short-lived SID's join and leave
atomically even when whole-second provider timestamps cannot order it
against a previous SID. A definitive snapshot can also settle pending
evidence; it must never revive an exact departed tombstone.
Provider event time and server receipt time have independent clocks.
A provider receipt timestamp orders only comparable provider evidence;
local acceptance, reconciliation and operation settlement never manufacture a
provider-clock watermark. Definitive snapshots use exact SID, binding,
generation and an unchanged durable participant snapshot.
The SFU registry and XMPP presence cleanup remain projections of accepted
media evidence; a durably rejected stale departure cannot mutate either.
An exact departure of historically admitted media may still be recorded,
but cannot project against a newer published media admission. A current
media admission can survive an XMPP connection reload; current and legacy
provider receipts retain their existing exact SID-scoped cleanup. Deferred
SID-scoped cleanup rechecks the latest durable admission before replay.
Reconciliation must use stable provider room/participant observations and
recheck the binding and participant state under the owning writer before
accepting missed observations. Authorized provider enforcement keeps its
existing #3425 execution and ownership fences: healthy moderation clears
local media state immediately and hands the exact remote effect to the
owning durable outbox. A provider-unavailable path retains a typed
authorization recheck; ordinary voice convergence must not infer a removal
cause merely from subsequent nonoccupancy.

Audit attribution uses exact evidence already checked by the provider
executor; it must not require an additional provider probe or make
authorized enforcement depend on optional audit evidence. Where the
operation and an admitted media observation can be attributed, the owning
writer records its exact removal marker before provider mutation and
settles it with the operation's result. Missing or ambiguous evidence must
not invent a subject or block an otherwise authorized provider operation;
authenticated lifecycle observations and reconciliation remain the
authoritative acceptance boundary. Explicit moderation, stale
authorization and displaced-device retirement have distinct persisted
removal causes. A confirmed voluntary departure remains a leave. Historical
unattributed work is never relabeled.

An exact removal marker is attributable only while its provider operation
owns the corresponding durable reservation. Terminal or abandoned work
must settle that reservation and its marker without inventing a successful
removal. Exact retirement work remains retryable on infrastructure
uncertainty. A departed tombstone cannot be revived by provider cleanup.

The provider is external: the database cannot roll back an external media
connection or RPC. Atomicity here means the durable logical acceptance of a
provider observation or start/end reservation and the corresponding record,
not a distributed transaction with LiveKit. Webhook or outbox retries must
reapply projection effects without duplicating records.

`CallId` and its correlation key identify the reusable room name for a MUC
call; lifecycle records also carry the exact durable binding ID. The subject's
account home is resolved separately from the addressed call owner. An account
from another served tenant is a visitor, and only the owner's database receives
the record. How a visitor joins is in
[Visitors](call-sfu-binding.md#visitors); the audit layer adds no access of its
own. Room participants retain
the room and XEP-0421 occupant ID in the record. Guest subjects retain the
invitation ID and temporary JID independently of the grant's lifetime.
Room-effect removals without an authenticated human actor record the
responsible service and the removal cause.

The call correlation key is stable for the reusable call ID; an action's
OpenTelemetry trace ID is stored separately when available. A provider
receipt without a propagated trace has no trace ID. The database rejects
audit updates and replacement, while deletion authority is restricted by
the retention/purge service boundary rather than a SQL DELETE trigger.

A `host_mute_all` record names the room moderator, the bound SFU, and
the participant subjects and track SIDs selected for mute. It uses the
same subject types as participant joins. The transaction verifies that the
binding is still active before recording the intent. The command sends
track mute RPCs after the commit. The IQ response reports provider outcomes.

## Media access

A participant either may publish media (`publisher`) or only receives it
(`viewer`). The value is the participant's grant on the SFU, typed as
`media_access`. It is not the subject kind: `visitor` there means an account
of another tenant, and it is not the XEP-0045 visitor role either, which is a
viewer only in a moderated room (see
[Viewers](../../../docs/operations/tenant-calls.md#viewers)). A direct call's
parties are always publishers.

Signaling stores the media access of the token it is about to release with
the admission, in the binding's owning database. A `participant_joined`
record carries the access its admission held when the join was accepted. The
observed participant keeps its own copy from that moment: a join receipt that
could not be ordered is recorded later with the receipt's time, and still
says what held then.

The join record therefore states the access the room had decided for that
participant, which is not always the grant the SFU held at the instant of the
join. A voice change settled while the identity holds a token but is not
connected is stored without a push, since there is nobody on the SFU to
update. A revoke also invalidates the tokens already issued. A grant does
not: the holder of an earlier viewer token then joins as a viewer on the SFU
while the join record says `publisher`, until the re-assertion on the
`participant_joined` webhook pushes the grant. In the other direction, a
token minted from a voice read just before a change settled is admitted with
the value it was minted with; the record then matches that token, and the
periodic voice reconciliation corrects the SFU without a record (see below).

A voice grant or revoke for a participant in the call appends
`participant_media_access_changed` with the new value. Every voice change in
a room with a bound call leaves a durable authorization recheck, whose drain
derives the occupant's current voice under the identity's provider-operation
claim and confirms the grant on the bound SFU. The transaction that releases
that claim also stores the access and appends the record, so a change record
is written only after the grant update succeeded. That update pushes the
grant when the SFU lists the participant. A participant the audit trail still
holds as joined but the SFU no longer lists, because their departure has not
been observed yet, gets the record without a push. It is a compare-and-set on
the stored access: a repeated
confirmation, a retry after a crash, and a recheck that changed nothing (a
participant made moderator) write nothing. If the audit write fails, the
claim is still released and the obligation stays queued, so the idempotent
grant is confirmed and recorded again.

- The actor is the service `room_voice`. The moderator or configuration
  change behind the decision is not carried to the call, so the record names
  no person.
- A change confirmed before the participant joined writes no record. It is
  stored, and the join record carries it.
- A token refresh never changes the stored access of an identity that has
  media in the call. From the join on only a confirmed grant does, so a
  refresh that races a voice change can neither hide the change nor put an
  older value back.
- A change confirmed while a join receipt is unordered is held back and
  recorded when that receipt is accepted as a join. A receipt settled by its
  own departure records the join and the leave only.
- A departure does not repeat the media access: it is the last value recorded
  for that subject in the call.

Two paths push a grant to the SFU without a durable recheck and write no
change record: the periodic voice reconciliation and the re-assertion on a
`participant_joined` webhook. Both repeat a decision that normally already
went through the recheck. They are the only writers when a voice changes
without a moderation action or configuration change, for example when an
occupant's XMPP session is rebuilt and its role is derived again while its
media stays connected. Then the SFU grant is corrected and the trail keeps
the earlier value. A reconnect does not correct it: while the identity has
media in the call a token refresh keeps the stored access, and the
reconnect's join record copies it. Only a confirmed change does, or a
departure followed by a new admission. A deployment
without durable call bindings has no call audit trail at all.

## Storage contract

Schema version 7 introduces `audit_records` and transient call admission and
participant observation tables, including pending exact join evidence, plus
explicit removal and retirement provenance on the teardown outbox. Ordinary audit producers have only an
append operation taking their existing write transaction. The database rejects
updates and replacement of existing IDs. The lifecycle reader selects call
starts, ends, joins, and departures. The host-mute reader selects mute intents.
Tenant-scope call records can have no call ID and have their own typed readers. Moderation
queries select only the moderation kind and an exact space
JID (the room JID is optional, e.g. for a DM report). These are storage
operations, not permission checks. The owning runtime must already be resolved
before a producer opens its transaction. The hourly retention pass visits only
tenants with their own databases and deletes records strictly older than the
tenant's retention, read from the manifest at each pass, in 512-row batches with a four-batch per-tenant and
64-batch global per-pass budget. It rotates tenant order, yields between
batches and checks shutdown and tenant eviction. The first sweep is delayed
until the normal interval. Only the retention path and tenant purge may remove
audit records; update and replacement are rejected by database triggers.

Schema version 9 adds `call_settings_recorded`: one row holding the call
settings last compared with the trail (#3334). A pass that finds the settings
in force differ appends one `call_setting_changed` record per setting (kind
`call`, no call ID, the setting and its old and new value in the payload, the
tenant configuration as the service actor) and replaces the row in the same
transaction. Replicas that see the same change therefore record it once.
`read_call_setting_changes` is the typed reader; the lifecycle reader does not
return these records.

Each authorized live-call command stage writes one record to the addressed
tenant's call trail. The `owner_call*` event names describe the commands.
The payload identifies the actor as a tenant owner account or a deployment
operator UUID and records the result.

- Listing and the End prompt record the live call count, including zero.
  They read the inventory and write the audit record in the same transaction.
- End All records the confirmation prompt. Submissions to either ending
  command record the number of new termination requests or a refused result.
  A known binding in an End submission is searchable by call and binding ID,
  and by room JID for room calls.
- Cancellation and rejected command actions have their own action record.

Termination requests commit with their command audit record. Once the bound
SFU confirms an administrative end, the lifecycle event records its SFU ID,
the original actor, and reason `tenant_owner` or `deployment_operator`.
Schema v15 preserves pending owner requests and adds operator attribution
to the termination fence. Removing a grant cannot change the attribution
of an accepted request.

Schema version 17 adds `media_access` (`publisher` or `viewer`) to
`call_audit_admissions` and `call_audit_participants`. Rows written before it
read `publisher`, the only access the trail could express. A
`participant_joined` payload written before v17 has no `media_access` field.
The typed reader returns such a record with no media access: an absent field
means the record predates v17, not that the participant was a publisher.
Every join written since carries the field. The lifecycle reader also returns
`participant_media_access_changed`.

Like the other tenant migrations, the v6→v7 step and schema version stamp
commit in one transaction. A failed migration leaves v6 intact. This is a
forward-only migration: rolling back a deployed binary that expects schema v6
requires restoring its pre-migration database snapshot, not deleting audit
records or editing the version stamp.

## Verification requirements

1. Introduce the versioned tenant schema, typed audit records, transactional write
   and kind-filtered read seams, and retention. Test fresh and migrated databases,
   rollback, immutability, cutoff and tenant separation.
2. Establish a durable call-lifecycle transition boundary before externally
   acknowledging an accepted transition. Use the owning tenant's services;
   preserve existing generation, SID, occupancy and registration fences. Store
   the call correlation key as well as the action's trace identifier.
3. Connect all accepted signaling, webhook and reconciliation transitions to the
   boundary; distinguish retries, replacements, voluntary departure and removal.
   The provider is external, so observation acceptance and administrative intent
   are the database transaction boundary, not a distributed transaction with
   LiveKit. Verify recovery and rollback rather than logging after the fact.
4. Run the dedicated storage/lifecycle tests, workspace checks and independent
   spec/standards review. Do not advertise an audit-complete lifecycle until all
   existing transition paths share the boundary.

## Moderator removal

The XEP-0050 command `urn:waddle:call:remove:0` runs on the bare room JID.
Both form stages require a live room moderator. A choice combines the current
binding and the person's opaque room occupant ID. The server checks the
provider's roster again before accepting the choice.

Tenant schema v16 stores the decision in `call_admission` by binding and bare
account. A host removal appends one `host_remove` event with the acting
moderator, admitted subject and SFU. The subject comes from token admission,
preserving a guest invitation or a visiting account's home tenant. The same
transaction enqueues SID-fenced ejections on the bound SFU. Completion
acknowledges that durable decision. Provider retries run through the existing
teardown outbox. A subsequent join observation or occupancy scan enqueues
another ejection for a new SID even if the device has a still-valid token.
Ending the binding clears admission decisions and leaves the audit trail
subject to the tenant's usual retention policy.

## Waiting-room admission

The owning tenant records these events as kind `call`. Each names the room,
call and binding. The wait change and its record commit together.

| Event | Actor | Subject field |
| --- | --- | --- |
| `knock` | The account that started waiting | Omitted. The actor is the waiter. |
| `knock_admitted` | The moderator who admitted the waiter | The waiting account |
| `knock_denied` | The moderator who denied the wait | The waiting account |
| `knock_expired` | The waiting-room service | The waiting account |
| `knock_withdrawn` | The waiting account, or the waiting-room service if it closes the wait at timeout because the account is no longer held | Omitted for an account actor. The waiting account for a service actor. |

An account is the actor when it withdraws, knocks again when no longer held,
or passes the gate while waiting. A wait that ends with the call is covered by
the call's end record.

# Tenant call audit trail (#1569)

## Transaction boundary

The audit trail is tenant-local durable data, not telemetry. The tenant that owns
an addressed call owns its records, even when the subject is an account on a
co-hosted tenant. Retention is initially 365 days; #3334 will supply the effective
tenant setting. The current persistence substrate is the tenant-local Turso
database (ADR-0022), rather than a second database service.

The store must accept the caller's transaction: a successful transition and its
audit records commit together, and a failed write or rollback exposes neither.
Records are immutable and only retention or tenant purge removes them. Record
kind distinguishes call and moderation records so the read authorization layers
in #3343 and #2036 can be implemented separately.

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
SID-fenced projection while the durable trail waits for a definitive snapshot.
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
accepting missed observations. Explicit live-room moderation and stale-token
eviction use the durable authorization-recheck operation, which persists an
exact removal decision before provider I/O. Displaced-media retirement carries
a persisted cause; the same generation-fenced operation used for a confirmed
voluntary leave does not imply a removal, even before its binding can be
resolved. An exact removal marker is attributable only while its provider
operation owns the corresponding durable reservation; terminal or abandoned
work must settle that reservation and its marker without inventing a
successful removal. Historical admitted media may be recovered for a current
authorized removal only from a definitive exact provider observation, not
from a new signaling grant or an unverified historical receipt.
Historical unattributed work is
never relabeled. Ordinary signaling cleanup is not treated as moderation
without evidence; a provider departure is its logical acceptance boundary.

The provider is external: the database cannot roll back an external media
connection or RPC. Atomicity here means the durable logical acceptance of a
provider observation or start/end reservation and the corresponding record,
not a distributed transaction with LiveKit. Webhook or outbox retries must
reapply projection effects without duplicating records.

`CallId` and its correlation key identify the reusable room name for a MUC
call; lifecycle records also carry the exact durable binding ID. The subject's
account home is resolved separately from the addressed call owner. An account
from another served tenant is a visitor, and only the owner's database receives
the record. Existing signaling restrictions still apply; the audit layer
does not add cross-domain Jingle or guest access. Guest grants, tenant-owner/
deployment-operator termination powers, and per-tenant retention settings
belong to their own feature tickets.

## Storage contract

Schema version 7 introduces `audit_records` and transient call admission and
participant observation tables, plus an explicit retirement cause on the
teardown outbox. Ordinary audit producers have only an
append operation taking their existing write transaction. The database rejects
updates and replacement of existing IDs. The lifecycle reader selects its four
event types within the call kind; tenant-scope call records (such as policy
changes) can have no call ID and will have their own typed readers. Moderation
queries select only the moderation kind and an exact space
JID (the room JID is optional, e.g. for a DM report). These are storage
operations, not permission checks. The owning runtime must already be resolved
before a producer opens its transaction. The hourly retention pass visits only
tenants with their own databases and deletes records strictly older than the
365-day cutoff, in 512-row batches with a four-batch per-tenant and
64-batch global per-pass budget. It rotates tenant order, yields between
batches and checks shutdown and tenant eviction. The first sweep is delayed
until the normal interval. Only the retention path and tenant purge may remove
audit records; update and replacement are rejected by database triggers.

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

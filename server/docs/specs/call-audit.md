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

The current `SfuService` mutates a synchronous, process-local registry. A
post-transition audit callback cannot roll that mutation back on database
failure, and registration does not necessarily mean that a participant joined
the media provider. Moreover, #3302 owns the durable call-to-SFU binding
required for recording the SFU on call start and attributing replacement/drain
ends. The storage foundation deliberately does not attach an unaudited or
best-effort lifecycle hook. Once the durable binding and transition boundary
exist, append records in the same transaction that accepts each transition.
`CallId` and its correlation key identify the reusable room name for a MUC
call, not an individual incarnation. The durable binding must additionally
provide the incarnation and stable event identities needed for crash replay;
the storage API does not itself infer those identities from the room name.

## Storage contract

Schema version 7 introduces `audit_records`; ordinary producers have only an
append operation taking their existing write transaction. The database rejects
updates and replacement of existing IDs. The lifecycle reader selects its four
event types within the call kind; tenant-scope call records (such as policy
changes) can have no call ID and will have their own typed readers. Moderation
queries select only the moderation kind and an exact space
JID (the room JID is optional, e.g. for a DM report). These are storage
operations, not permission checks. The owning runtime must already be resolved
before a producer opens its transaction. The hourly retention pass visits only
tenants with their own databases and deletes records strictly older than the
365-day cutoff, in bounded batches.

Like the other tenant migrations, the v6→v7 step and schema version stamp
commit in one transaction. A failed migration leaves v6 intact. This is a
forward-only migration: rolling back a deployed binary that expects schema v6
requires restoring its pre-migration database snapshot, not deleting audit
records or editing the version stamp.

## Implementation sequence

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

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

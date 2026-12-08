# ADR-0022: All storage is per-tenant Turso; no global store

Status: proposed

## Decision

Every durable table lives in the owning tenant's Turso database
(`<data_dir>/<tenant>.db`, `turso` crate). There is no global `control.db`, no
sqlx, no Postgres backend and no clustering layer. The only state outside a
tenant database is what exists before a tenant can be resolved, and that is
the tenant manifests themselves (files in `WADDLE_TENANTS_DIR`) plus, if and
only if tenants are ever placed on more than one process, a small placement
lease store that already exists (`waddle-tenancy/src/placement_turso.rs`).

## Why

Today `WADDLE_DB_DRIVER=turso` selects sqlx SQLite on one `control.db`. All
XMPP traffic (MAM, inbox, ingress, SM, roster, pubsub, push, ...) serialises on
one writer lock, while only users/identities/spaces/jobs are per-tenant.
Per-tenant files give one writer per tenant, real isolation (deleting or
exporting a tenant is a file), and a shard unit for later placement.

## Inventory

All ~130 tables in `sql/v1..v3` and the runtime-created tables are keyed by a
user JID, room JID or tenant id, so each is tenant-local. Tenant is resolved
from the JID domain (`TenantResolver::tenant_for_jid`) or from authenticated
session context, never from request data.

| Group | Tables | Destination |
|---|---|---|
| Accounts | users, native_users, auth_identities, pending_auth, device_auth, xmpp_auth_codes, xmpp_oauth_grants, retired_account_jids, account_* (resource bindings/operations, session-ending), account_last_activity, user_avatar_*, vcard_storage, private_xml_storage, push_* (devices, nodes, registrations, locks, jobs, vapid keys) | tenant DB |
| Messaging hot path | mam_messages, mam_archive_sequences, inbox_entries, ingress_* (all), sm_* (sessions, unacked, windows, durable ops, ingress appends), pending_delivery*, group_dm_archive_boundaries, dnd_projection*, notification_*, groupchat_notification_recovery, p21_receipt_operation_results | tenant DB, one file, so the ingress unit of work stays a single atomic transaction |
| Social graph | roster_items, roster_versions, blocking_list, entity_caps (content-addressed cache, duplicated per tenant) | tenant DB |
| Rooms and spaces | channels, channel_space_links, messages, reactions, attachments, link_preview_media_refs, upload_slots, spaces_metadata, permission_tuples (already carries tenant_id; column dropped), muc_*, clustering_muc_* (renamed muc_*), call_teardown_outbox, xmpp_occupancy_authority | tenant DB |
| PubSub/PEP | pubsub_* | tenant DB |
| Extensions | extension_*, provider_webhook_deliveries, tenant_jobs, remote_participants | tenant DB (already partly there) |
| S2S | s2s_* (federated spaces, correlations, remote room state, subscriptions) | tenant DB: a peer relationship is always with one local tenant's domain |
| Placement | tenant_placement_leases, tenant_placement_fence(s) | existing placement_turso store; unused with one replica, kept as is |
| Deleted | clustering_claims/nodes/keypair_slots/peer_allowlist/steal_intents/orphan_reaper_cursors, tenant_registry_tenants, `_migrations`, test tables (admission_* is kept, see corrections) | removed with Postgres and clustering |

Cross-tenant state that is genuinely global: none. Anything that today scans
all rows (reapers, janitors, admin listings, recovery sweeps) becomes "for each
loaded tenant", driven by the manifest list.

## Corrections from architecture review

- One ingress transaction touches MAM, inbox, SM, pending delivery, users,
  uploads, push locks, MUC and extension tables (`ingress_uow/remote_recipients.rs`,
  `extension_grants.rs`); account retirement spans users, S2S and pending
  delivery (`auth/retirement.rs`). Tables cannot move subsystem by subsystem.
  All tables of a tenant switch together behind one switch, after tenant
  plumbing lands on its own.
- Not everything is tenant-local: the broker admission and credential ledgers
  are process-wide Turso files (`extension_inference_host.rs`); `admission_*`
  is NOT deleted and its sqlx fallback moves to turso first. VAPID keys are
  server-wide (copy per tenant). Provider webhooks resolve no tenant (tenant
  goes in the URL path). Singleton rows are seeded per tenant.
- Missing from the inventory: `sessions`, `notification_outbox`,
  `notification_candidates`, `webhook_deliveries`, `clustering_muc_admin_receipts`,
  `clustering_muc_room_lifecycles`, `clustering_muc_room_affiliations`,
  `notification_outbox_owner_state`, `sm_revision_*`, `ingress_mailbox_entries`,
  `ingress_direct_requests`, and `sql/migrations/2026-2029`. The tenant file's
  existing narrow `users`/`auth_identities`/`spaces_metadata` are unused and are
  replaced by one consolidated tenant baseline schema.
- `_lineage` backs readiness and `ingress_protocol_epoch.lineage_uuid`; it
  needs a per-tenant replacement, not deletion.
- The gitops tree has a `waddle-server` HelmRelease on Postgres with
  clustering and 2 replicas. The owner confirmed it and Postgres can be killed:
  it is decommissioned with no data migration, then Postgres and clustering are
  deleted from the code.

## Design

1. **`TenantRuntime`, injected at construction** (supersedes "thread a
   tenant through `global()`"). Today `AppState` is one per deployment: one
   `db_pool`/`DbActor`, one `room_registry` built with one `muc_domain`, one
   `spaces_jid`, one pubsub/inbox/spaces store. A `TenantRuntime` owns the
   tenant-scoped subset of that: its DB actor, stores built on it (roster,
   blocking, MAM, inbox, SM, pubsub, push, entity caps), its user and room
   registries, domains, permission actor and janitors. `AppState` keeps only
   process-wide things and a `TenantRuntimes` map (same pattern as
   `TenantExtensions` from #3051). The tenant is resolved once at the edge
   (Host/session for C2S and HTTP, room JID for webhooks and S2S) and the
   runtime is handed to session actors, handlers and janitors when they are
   built. No tenant parameter in DB messages, no per-operation domain lookup;
   cross-tenant operations take the other tenant's runtime explicitly. Stage 1
   builds the default tenant's runtime from the existing objects (identical
   behaviour), then areas convert one at a time.
2. `TenantDb` (one owner thread per open tenant, see gate results) on `turso` behind the same `Database`/`Transaction` interface:
   cancellation-safe transactions (rollback on drop, or poison and roll back on
   next acquire; ingress cancels at 100/250 ms), busy/conflict retry with
   jitter, a dedicated IO thread if the gate shows blocking IO, a read
   connection pool per tenant, a re-entrancy audit (one connection per tenant
   deadlocks code that reads through a second pooled connection today), and
   `cache_size` tuning. One consolidated baseline schema replaces runtime
   attach DDL, exact-DDL checks and `__new`/RENAME rebuilds.
3. WAL; MVCC off (see Why). Revisit per tenant after a benchmark.
4. Pool: `ensure_tenant` goes through the pool and fd accounting; startup
   migrations are version-checked so startup does not scale with tenants
   (an older tenant file migrates forward on open, see Tenant schema versions);
   eviction checkpoints do not run inline on a hot caller.
5. Data migration: offline `waddle-server migrate-control-db`, row counts
   verified. Tenant derives from JID domain, never from `tenant_id` columns;
   rows without a JID (`call_teardown_outbox delete_room`,
   `clustering_muc_destroy_outbox` payload, `ingress_*`, `sm_*`) are joined
   through their owners. Transient auth tables are dropped. Needs volume
   headroom for a full copy. Once a tenant file takes writes, `control.db` is
   stale (no rollback). Never open a live tenant file with `sqlite3`.

## Tenant schema versions

A tenant file stamps its schema in the singleton `schema_version` table.
`TENANT_BASELINE_SQL` (`waddle-tenancy/sql/tenant_baseline.sql`) is the
current schema and `TENANT_SCHEMA_VERSION` its version; templates are built
from it. `TENANT_MIGRATIONS` (`waddle-tenancy/src/tenant_schema.rs`, SQL in
`waddle-tenancy/sql/migrations/`) is an ordered chain of `{ from, to, sql }`
steps. Opening a tenant with `with_expected_schema_version` applies the steps
from the stored version up to the expected one, each in its own
`BEGIN IMMEDIATE` transaction that re-reads the version under the write lock,
runs the step and stamps `to`, so a concurrent opener of the same file skips a
step already applied. A file with no `schema_version`, a newer version, or a
gap in the chain is refused without writing.

Any change to the baseline bumps `TENANT_SCHEMA_VERSION` and adds the
migration from the previous version. `waddle-tenancy/tests/tenant_schema.rs`
builds the previous baseline from a fixture, migrates it and compares its
tables, columns, foreign keys, indexes and triggers with a fresh template;
update the fixture to the previous baseline with each bump.

| Version | Change |
| --- | --- |
| 1 | consolidated baseline |
| 2 | drops `channels.federated` and `s2s_federated_spaces` (federated room setting removed, #3284) |
| 3 | adds `channels.room_secret_hash` (password-protected rooms, XEP-0045 §7.2.1) |
| 4 | adds `inbox_entry_moves` (resumable stranded inbox-row moves) |
| 5 | adds `pubsub_item_moves` (resumable stranded PubSub-item moves) |
| 6 | adds `call_sfu_providers` and `call_sfu_bindings` and extends `call_teardown_outbox` without discarding v5 rows (durable SFU identity and call incarnations, #3302) |

The v5→v6 step migrates on open and does not require a separate owner Job.
It does not adopt calls started by binaries predating durable bindings; drain
those calls before deployment. A v5 binary cannot open migrated tenant files.
See the [call cutover and rollback runbook](../../../docs/operations/tenant-calls.md#upgrade-to-durable-call-bindings-tenant-schema-v6).

## Gate results (turso 0.8.4, `waddle-tenancy/tests/turso_gate.rs`)

- Schema: v1-v3 plus migrations apply (118 tables, 274 indexes, 10 triggers);
  triggers with `RAISE(ABORT)`, partial indexes, FK cascade, `SAVEPOINT`,
  `AUTOINCREMENT`, `main.` names, ALTER, UPSERT, RETURNING and every
  `wal_checkpoint` mode work. `Connection::execute` errors on row-returning
  statements; use `query`. Migrations 2026/2029 duplicate v1 and are folded into the baseline.
- **Cancellation is unsafe**: a dropped future leaves the transaction open on
  the shared connection, and the next user sees or commits its writes.
  Requirement: each tenant's connection is owned by one dedicated thread
  (below); a request is a message and a transaction is one closure, so
  cancellation cannot interleave statements, and the thread rolls back on any
  abandoned transaction.
- **turso blocks the calling thread**: a large commit stalled a current-thread
  runtime for 1.19 s and small fsync commits for up to 190 ms. Requirement:
  all turso calls run on dedicated per-tenant (or small shared pool of) OS
  threads, never on tokio workers.
- Write speed: ~285 commits/s of a 20-statement transaction per tenant file at
  default sync, p99 8 ms. That is per tenant, so the aggregate scales with
  active tenants and is no worse than the ~500-2,000 global estimate for a
  single tenant. `synchronous` pragmas had no reliable effect; do not depend on them.
- Cost per tenant: ~0.7 s to create a file with the full schema (so
  provision from a prebuilt template file and version-check on open), 2 fds per
  open file, ~3.6 MB RSS empty and ~5.7 MB after writes. The pool is bounded by
  memory (`cache_size` and a max open count), not fds.

## PR sequence

0. Gate (turso 0.8.4): `RAISE(ABORT)` triggers, 21 partial indexes, FKs with
   cascade, `SAVEPOINT`, `AUTOINCREMENT`, `main.`-qualified names,
   `wal_checkpoint` modes, cancellation safety, blocking IO on a 1-CPU pod,
   memory with N open tenants, startup with N tenants, write benchmark.
1. `TenantRuntime` + `TenantRuntimes`, then convert areas (sessions/ingress, registries, HTTP routes, janitors, admin) one PR each; no storage change.
2. `TenantDb` + consolidated baseline schema + CI matrix running the suite on both backends.
3. Per-tenant lineage/readiness/protocol epoch; broker ledger fallback on turso.
4. `migrate-control-db`.
5. One switch (`WADDLE_STORAGE=tenant-turso`, default off) moving all tables of
   a tenant at once; prod cutover. Room/extension tables rebase on #3051.
6. Delete the sqlx SQLite path, global `DbActor`, control.db, colocation checks.
7. Separately, last: remove the Postgres `waddle-server` gitops release, then
   delete Postgres and clustering (operator CRD rules, FSM, resources, charts,
   232 cfg files). No Postgres data migration. CNPG stays for SpiceDB.

## Risks

- **Turso engine maturity/compat**: triggers, FTS, `PRAGMA`s, ALTER. Mitigated by gate PR 0.
- **fd limits**: 3 fds per open tenant DB. Each tenant's database stays open
  for the life of its runtime, so size RLIMIT_NOFILE for the tenant count.
- **One connection per tenant behind a mutex** serialises that tenant's reads
  too. Needs a small read-connection pool per tenant (WAL allows concurrent readers).
- **Retries**: transaction bodies must be idempotent; ingress already is.
- **Per-tenant all-rows sweeps** multiply with tenant count; use the manifest
  list and a cap on concurrent sweeps.
- **Cutover**: Recreate deploy, one RWO volume. Migration runs once offline
  before first boot of the new image; control.db is retained until verified.
- **Loss of clustering/Postgres**: multi-replica is gone until tenant
  placement (leases) is wired. That is the intended scaling path.
- **Coordination**: #3051 (per-tenant extensions) touches tenant storage; PR 5
  waits for it and the "restricted Postgres role" parts of it become moot.

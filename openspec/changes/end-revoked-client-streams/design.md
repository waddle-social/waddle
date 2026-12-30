## Context

- A grant is a `sessions` row plus an `xmpp_oauth_grants` row. Revoke deletes the session, then the grant (#3762). Logout (`POST /api/auth/logout`) and the expiry janitor delete only the session row; the orphan grant is swept later.
- A live stream holds `authenticated_session` privately in its connection task. Only the ingress commit re-reads the row (`ASSERT_PRINCIPAL_SQL`, keyed by `auth_context_id`). `auth_context_id` is a random UUID with a unique index and is documented as non-secret; `sessions.id` is the bearer token and must not enter the ledger.
- The connection registry holds no principal today, and in-memory detached sessions carry none. Durable `sm_durable_sessions.auth_context_id` exists.
- Retirement already solves "end sessions on every replica": the request ledger (`account_session_ending_requests`) in the account's tenant database, replica leases, a 1 second poll over every served database, acknowledgements. Its routine `end_account_sessions` also discards the account's offline store and its stanzas, and marks the account retired, which is wrong for a revoke.
- Topology: production runs one server process today. The operator rejects Turso with more than one replica (`validation.rs`, ADR-0022). The design must work unchanged when several replicas return, but it is specified and tested against "the replica that holds the stream", and cross-replica behaviour is tested with two states over one pool.

## Options

### A. Auth-context request in the existing ledger (recommended)
Any delete of a grant's session records a request naming the login's `auth_context_id`, in the same atomic write (`DbExecuteAtomic`, same tenant database): `INSERT ... SELECT auth_context_id FROM sessions JOIN xmpp_oauth_grants ...` then the deletes. Replicas take it up on their normal poll.
- Idle cost: none. Per delete: one insert, two ack writes per replica (observed, completed).

### B. Re-validate the session on a timer or per stanza
Each connection re-reads its row. Cost scales with open third-party connections; latency up to the interval; detached sessions not covered.

### C. Accept the gap
Leaves the listing inaccurate (XEP-0494 Security Considerations) and everything above open. Not recommended.

## Decisions (proposed)

1. **Close**: yes (A).
2. **Trigger**: every deletion of a session that has a grant row (revoke, logout with an access token, expiry), not only the revoke IQ, so a client cannot make its grant unrevocable. SCRAM-owner sessions (`native_resume_only`) are never touched.
3. **Atomicity**: the request is inserted in the same `DbExecuteAtomic` as the deletes; a failed insert rolls the delete back. Bulk expiry inserts one request per expired grant session in the same statement batch.
4. **Ending routine**: a new routine, not `end_account_sessions`. It ends only streams and detached sessions whose auth context matches. It does not discard offline messages, does not mark the account retired, and does not use JID-keyed invalidation (an owner session on the same resource stays).
   - Detached sessions come from `detached_sessions_of_account` (records carry the principal) and are ended through the terminal session path. Their unacknowledged stanzas are promoted as XEP-0198 requires ("treat as a stanza sent to an unavailable resource": offline store, live resource or error), not discarded. Unavailable presence and room departure are broadcast.
   - Live bound streams are found through the registry, which therefore publishes the auth context at registration.
5. **Stream error**: a new stream-end origin (not `AccountRetirement`, not the `<conflict/>` default) producing `<not-authorized/>`, then close; the session is terminated, not detached. XEP-0494 prescribes nothing; RFC 6120 4.9.3.12 is a loose fit, RFC 7628 5 allows a resource server to disconnect clients unilaterally. Precedent is Waddle's own retirement path.
6. **Unbound and late binds**: after a binding is published, one `resolve_principal` read of the stream's auth context. If the row is gone the bind is refused with the RFC 6120 7.6.2.2 `<not-allowed/>` bind error and the stream is closed. If it is present, publication preceded the delete and the poll's registry scan will see the stream. This needs no revoked-context set, no resweep and has no 24 hour limit. A storage error refuses the bind (fail closed). An authenticated stream that never binds holds nothing and is closed at its next bind attempt.
7. **Resume**: both resume paths already read the principal and answer `<failed/>` (principal unavailable before the poll, item-not-found after); no new code, a test pins it, and the test also covers a stream presenting a revoked context while resuming a session stored under another login.
8. **Does revoke wait?** No. The IQ result returns once the transaction commits.
9. **Fairness**: the current pass runs every tenant's requests serially and a failed acknowledgement returns early, skipping later requests and the resweep, and one stuck close costs 10 s per pass. Because any owner can now create requests, the pass continues past a per-request error and runs requests with bounded concurrency across tenants, with per-tenant close waits not blocking others.
10. **Latency promise**: no hard number. Normal case: the next poll plus the pass time. The pass time across thousands of tenant databases is measured (task 6.2), not assumed.
11. **Prune**: the serving role deletes nothing by documented rule, so pruning moves to the session janitor (it already deletes sessions, as the owner role); the docs are updated.

## Residual access (explicit, not fixed here)
- Push registrations (`push_registrations`, `push_nodes`, `push_devices`) are keyed by bare JID and survive a revoke; an `xmpp:client:normal` client can create them and the handlers check no scope. Fixing it needs an auth-context column on those tables or a scope check; proposed as a separate change.
- An already fetched calendar feed URL (signed over the community) and already issued LiveKit tokens (10 minute TTL) keep working until they expire.

## Rollout
- Schema 21 to 22 migrates on open, one transaction per step. An old binary refuses a newer file, so mixed versions fail closed, and binary rollback is impossible once any tenant migrated; rolling back means restoring from a verified backup with data loss, as in the v16 runbook (`docs/operations/tenant-calls.md`). Production follows the latest image, so merging the implementation can trigger the migration: the rollout suspends, takes a verified backup first, and follows the runbook.
- Baseline, fixture and migration-equivalence tests are required by ADR-0022.

## Observability
Counters and a histogram with no tenant, JID or auth-context label and no JID or auth context in logs: streams closed, detached ended, requests completed (revocation only, not the retirement counters), revoke-to-completion latency, oldest pending request age, failed passes.

## Open questions for David
See the pull request description.

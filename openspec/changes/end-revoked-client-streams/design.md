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
   - Detached sessions come from `detached_sessions_of_account` (records carry the principal) and are ended with `replace_session` and `settle_terminal_session`. Unacknowledged stanzas of a detached session or of a terminated bound stream are treated as XEP-0198 says they SHOULD be ("as a stanza sent to an unavailable resource": offline store, live resource or error), not discarded. Unavailable presence is broadcast and rooms are left.
   - Live bound streams are found through the registry, which therefore sets the auth context on the `ConnectionEntry` before `register_route`.
5. **Stream error**: a new stream-end origin (not `AccountRetirement`, not the `<conflict/>` default) yielding `<not-authorized/>`, then close. Its touch points are `is_terminal`, `is_transfer`, `force_detach_close`, `force_detach_cause` and the matches in `connection.rs`. XEP-0494 prescribes nothing; RFC 6120 4.9.3.12 is a loose fit; RFC 7628 5 allows a resource server to disconnect clients. Precedent is Waddle's own retirement path.
6. **Binds**: only logins that authenticated with a grant are checked (the marker is captured at authentication; SCRAM logins, including one whose session row failed to persist, are never refused). The principal is read twice: before `prepare_socket_bind` and before Bind 2 clears offline rows, so a refused bind displaces nobody and discards nothing; and again after the binding is published. If the first read finds the row gone, the stream gets a `<not-authorized/>` stream error and is closed (registration failures emit only stream errors, and Bind 2 has no bind IQ, so a `<not-allowed/>` IQ error does not fit). If the second finds it gone the binding is retired and the stream closed; if it is present, the poll's scan will see the stream. A storage error gives `<internal-server-error/>` and closes. This has no 24 hour limit and needs no revoked-context set or resweep.
7. **Resume**: today both resume paths resolve only the stored principal, and `authorize_resume` compares the presented one by bare JID and epoch only, then stores it. So a stream whose own login was revoked can still get `<resumed/>` for another login's session. This change adds code: resolve the presented principal's context too (a grant login only), refuse with `<failed/>`, and re-check the presented context after the resume finalizes, since a resume that finishes between the poll's stream scan and detached scan would otherwise be missed. A stored principal that is revoked already gives `<failed/>` (principal unavailable before the poll, item-not-found after).
8. **Does revoke wait?** No. The IQ result returns once the transaction commits. Logout, which today logs a failed delete and returns 204, must instead report failure when the delete or request fails.
9. **Fairness**: the pass runs every tenant's requests serially, a failed acknowledgement returns early, one stuck close costs 10 s per pass, and each poll reads at most 64 requests per database. Because owners can now create requests, and a bulk expiry can create thousands at once, the pass continues past a per-request error, runs requests with bounded concurrency across tenants, handles retirement requests before auth-context requests, and bulk expiry inserts requests in bounded batches so they cannot starve a Delete User wait. Each request also scans the process's connections; that cost is stated and measured.
10. **Latency promise**: no hard number. Normal case: the next poll plus the pass time. Acceptance for the measurement (task 6.2): an idle pass over 5,000 tenant databases completes well inside the 1 second poll; if not, the poll interval or the scan is changed before shipping.
11. **Prune**: the serving process already runs the janitor and `prune_session_endings` (Delete User calls it in process), so the janitor prunes auth-context requests too. Retention is the existing 2 days, longer than the 24 hour window. The documentation that says serving processes delete nothing is corrected.

## Residual access (explicit, not fixed here)
- Push registrations (`push_registrations`, `push_nodes`, `push_devices`) are keyed by bare JID and survive a revoke; an `xmpp:client:normal` client can create them and the handlers check no scope. Fixing it needs an auth-context column on those tables or a scope check; proposed as a separate change.
- An already fetched calendar feed URL (signed over the community), already issued LiveKit tokens (10 minutes by default, configurable to 1 hour), TURN credentials (1 hour by default, up to 24 hours), and an unused upload slot's 300 second PUT window keep working until they expire.

## Rollout
- Schema 21 to 22 migrates on open, one transaction per step. An old binary refuses a newer file, so mixed versions fail closed, and binary rollback is impossible once any tenant migrated; rolling back means restoring from a verified backup with data loss, as in the v16 runbook (`docs/operations/tenant-calls.md`). Production follows the latest image, so merging the implementation can trigger the migration: the rollout suspends, takes a verified backup first, and follows the runbook.
- Baseline, fixture and migration-equivalence tests are required by ADR-0022, and a v22 section is added to `tenant-calls.md` that repeats the v16 rule: no merge without verified backup evidence.
- Alternative that avoids the bump: encode the auth context in the existing 32 hex `request_id`. It overloads an id and needs a typed wrapper; recommended against, listed as a decision for David.

## Observability
The new counters and histogram carry no tenant, JID or auth-context label, and the new log lines carry none of them (existing log lines such as the connection teardown line are out of scope): streams closed, detached ended, requests completed (revocation only, not the retirement counters), revoke-to-completion latency, oldest pending request age, failed passes.

## Open questions for David
See the pull request description.

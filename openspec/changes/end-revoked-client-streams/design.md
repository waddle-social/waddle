## Context

- A grant is a `sessions` row plus an `xmpp_oauth_grants` row. Revoking deletes the session first, then the grant (3762).
- A live stream holds `authenticated_session` in memory. Only the ingress commit re-reads the row (`ASSERT_PRINCIPAL_SQL`, keyed by `auth_context_id`): a send fails with `PrincipalMissing`, which closes a non-resumable stream and silently drops the message on a resumable one. Receiving, presence, room joins, IQ/pubsub and non-ingress message forms never re-read it, so the stream outlives the revoke.
- Retiring an account already solves "end sessions on every replica": the owner's command writes a request into the account database's ledger (`account_session_ending_requests`), every serving replica holds a lease and polls the ledger each second (`auth/session_endings.rs`), ends the account's streams and detached sessions it holds, and acknowledges. The poll already walks every served account database, so a new request kind adds no polling cost.
- Constraints: a fixed pool of general replicas, nothing per tenant in Kubernetes, all data in Turso, no global store. The ledger is per account database and satisfies all three.

## Options

### A. Session-scoped request in the existing ledger (recommended)
Revoke writes a request naming the revoked login's `auth_context_id`, in the same write transaction that deletes the session and grant rows. `auth_context_id` is read before the delete. It is the non-secret identity of the login (the bearer token `sessions.id` is not used: the ledger must not hold credentials). It is carried by live streams (`auth/session.rs`) and links detached SM sessions to the login (`sm_durable_sessions`), which has no OAuth session id of its own. Each replica, on its normal poll, ends live streams and detached SM sessions whose auth context matches, with a new routine that ends only those (it does not call `end_account_sessions`, which also discards the account's whole offline store and adds the account to the retired set), and records completion. Detached sessions are ended by auth context, not by full JID, so an owner session that rebinds the same resource is not ended. Reuses leases and acknowledgements.
- Latency: normally one poll (about 1 second) plus teardown. Worst case is bounded by the 10 second stream-close wait, and requests within a pass run serially across tenants, so the spec promises a normal-case target, not a hard bound.
- Cost while nobody revokes: zero extra statements.
- Cost per revoke: one insert, and two writes per replica (observed, completed).
- Needs: a way to find streams and detached sessions by auth context, a request-table column, a tenant schema version bump, and a bind-time check (below).

### B. Re-validate the session on a timer or per stanza
Each connection reads its session row every N seconds, or on every stanza, and closes if it is gone.
- No ledger or lease changes, works across replicas by construction.
- Cost scales with open third-party connections: with N=30 s and 100k connections that is about 3,300 reads a second, constantly, to catch a rare event. Per stanza is worse.
- Latency up to N seconds. Detached SM sessions are not covered by a connection timer.

### C. Accept the gap
Document that revocation stops new logins and account management, not open streams. Zero work. The owner must change the password to cut an open stream.

## Decisions (proposed)

1. **Close or not**: close (A).
2. **Mechanism**: A over B.
3. **Stream error**: `<not-authorized/>` then close, as retirement does. XEP-0494 prescribes nothing. RFC 6120 section 4.9.3.12 is a loose fit (it speaks of stream negotiation); the precedent is Waddle's own retirement path.
4. **Request shape**: add a nullable `auth_context_id` to the ledger request; `account_jid` stays filled. Retirement requests keep their meaning. Replicas take up auth-context requests without requiring the account in the retired-JID ledger.
5. **Atomicity**: revoke deletes the session, deletes the grant and inserts the request in one write transaction (all in the same account database). A failure rolls the whole revoke back and the owner retries; there is no state where the grant is gone and no request exists.
6. **Bind race**: a stream that authenticated before the revoke can bind after the poll completed the request. Replicas hold the revoked auth contexts taken up within the window in a set (like `RetiredAccounts`), refuse a bind or resume whose auth context is in it, and re-sweep for streams that bound while the request was taken up, as retirement does (60 s resweep).
7. **Resume**: the server answers `<failed/>`, never `<resumed/>`. A revoked client that reconnects fails at SASL and never reaches resume, so the test uses a stream that authenticated before the revoke. Before the poll the resume is already refused as principal-unavailable; after it, the session is gone and the answer is item-not-found.
8. **Does revoke wait?** No. The IQ result returns once the transaction commits. Acknowledgement is observable in metrics only.
9. **Window and prune**: 24 hour request window. The only production caller of `prune_session_endings` is Delete User, so the revoke path calls it after a revoke too, or rows accumulate in tenants that never delete a user.

## Risks

- Request rows for auth contexts are credentials-free but identify a login; they are pruned with the ledger.
- A replica that is down misses nothing: it reads the window on start. Tests for this stop all replicas, since detached sessions are in the shared tenant database and a running replica would end them first.
- Matching is by exact auth context: the owner's other logins and other grants are untouched.

## Open questions for David

See the pull request description.

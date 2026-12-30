## Context

- A grant is a `sessions` row plus an `xmpp_oauth_grants` row. Revoking deletes the session first, then the grant (3762).
- A live stream holds `authenticated_session` in memory. Nothing re-reads the row after login, so the stream outlives the revoke.
- Retiring an account already solves "end sessions on every replica": the owner's command writes a request into the account database's ledger (`account_session_ending_requests`), every serving replica holds a lease and polls the ledger each second (`auth/session_endings.rs`), ends the account's streams and detached sessions it holds, and acknowledges. The poll already walks every served account database, so a new request kind adds no polling cost.
- Constraints: a fixed pool of general replicas, nothing per tenant in Kubernetes, all data in Turso, no global store. The ledger is per account database and satisfies all three.

## Options

### A. Session-scoped request in the existing ledger (recommended)
Revoke writes a request naming the revoked session id (in the same account database, after the session and grant rows are deleted). Each replica, on its normal poll, ends live streams and detached SM sessions whose session id matches, refuses a resume of that session, and records completion. Reuses leases and acknowledgements.
- Latency: at most one poll, about 1 second, plus teardown.
- Cost while nobody revokes: zero extra statements.
- Cost per revoke: one insert, one acknowledgement per replica.
- Needs: a way to find streams by session id (the registry is keyed by account and binding; the connection holds the session id), and a request-table change.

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
3. **Stream error**: `<not-authorized/>` then close, as retirement does. XEP-0494 prescribes nothing; RFC 6120 section 4.9.3.12 fits.
4. **Request shape**: add `session_id` (nullable) to the ledger request, and let `account_jid` stay filled. A retirement request has no session id and keeps its current meaning. Replicas take up session requests without requiring the account to be in the retired-JID ledger, since the account is not retired. The retired-accounts guard is not touched.
5. **Resume**: refused for a revoked session id. Resume already needs the session row, which revoke deleted; the spec makes that an explicit requirement with a test, covering the window where a detached SM session was persisted before the row went.
6. **Does revoke wait?** No. Unlike Delete User, the IQ result returns after the request is recorded, not after every replica acknowledges. The owner's list shows the client gone immediately. Acknowledgement is observable in metrics only.
7. **Window**: same 24 hour request window as retirement, so a replica that starts after a revoke still ends the session's leftovers.

## Risks

- Race: a stream authenticating with the session between delete and request. The session row is gone, so authentication fails; a stream that bound before is found by the poll. A new test must cover a bind in flight.
- A replica that is down misses nothing: it reads the window on start.
- Ledger growth: revoke requests are pruned with the existing prune.
- Unrelated streams of the owner (SCRAM, other grants) are untouched; matching is by exact session id.

## Open questions for David

See the pull request description.

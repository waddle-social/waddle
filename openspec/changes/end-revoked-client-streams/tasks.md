## 1. Schema and ledger
- [ ] 1.1 Nullable `auth_context_id` on `account_session_ending_requests`; schema 21 to 22 with baseline, fixture and migration-equivalence tests.
- [ ] 1.2 Request insert usable inside `DbExecuteAtomic`; `requests_to_complete` and completion filters accept auth-context requests without a retired JID.

## 2. Triggers
- [ ] 2.1 Revoke: one `DbExecuteAtomic` that inserts the request (`INSERT ... SELECT` joining `sessions` and the grant) and then deletes session and grant.
- [ ] 2.2 Logout and the expiry janitor record the request in the same atomic write for sessions that have a grant row; never for `native_resume_only` rows.
- [ ] 2.3 Prune old auth-context requests from the session janitor; update the docs that say serving processes delete nothing.

## 3. Registry
- [ ] 3.1 Publish the auth context with each binding at registration so a replica can list a login's bound streams.
- [ ] 3.2 New stream-end origin that yields `<not-authorized/>` (not `<conflict/>`).

## 4. Replica routine
- [ ] 4.1 Ending routine by auth context: close bound streams; end detached sessions via `detached_sessions_of_account` and the terminal path, promoting unacked stanzas, broadcasting unavailable presence and leaving rooms. No offline-store discard, no retired-account entry.
- [ ] 4.2 Completion criteria filter by auth context so the owner's detached sessions do not keep the request pending.
- [ ] 4.3 Pass robustness: continue past per-request errors, bounded concurrency across tenants.

## 5. Bind
- [ ] 5.1 After publication, read the principal; if gone refuse the bind with `<not-allowed/>` and close; on storage error refuse.

## 6. Tests and measurement
- [ ] 6.1 Revoke closes the revoked client's bound stream; leaves the owner's stream, an owner session on the same resource, and another grant's stream open; offline messages intact.
- [ ] 6.2 Pass time with thousands of tenant databases measured; document the result.
- [ ] 6.3 Two states over one pool: the stream on the other state ends on its next pass.
- [ ] 6.4 Logout with an OAuth access token, and expiry, end the stream; a later revoke is not needed.
- [ ] 6.5 Two-stream resume: stream B, authenticated before the revoke, resumes A's previd after it: `<failed/>`; also with a revoked presented context.
- [ ] 6.6 A stream authenticated before the revoke binds after it: `<not-allowed/>` then close; also after more than 24 hours.
- [ ] 6.7 Detached session of the revoked login: stanzas promoted, unavailable presence and room departure.
- [ ] 6.8 Crash after the commit and before the poll: restart ends it.
- [ ] 6.9 A failed request insert rolls the delete back; a failing acknowledgement for one tenant does not delay another.

## 7. Docs and rollout
- [ ] 7.1 `docs/operations/server-metrics.md`, `docs/operations/account-retirement.md`, ADR-0022 version table, `docs/xep-conformance-audit.md`, an operator note for a request that does not complete.
- [ ] 7.2 Rollout plan: suspend rollout, verified backup, migration runbook, stated rollback limits.
- [ ] 7.3 Follow-up issue for push registrations.

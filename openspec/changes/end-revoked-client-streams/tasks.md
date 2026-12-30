## 1. Schema and ledger
- [ ] 1.1 Nullable `auth_context_id` on `account_session_ending_requests`; schema 21 to 22 with baseline, fixture and migration-equivalence tests.
- [ ] 1.2 (retirement select requires `auth_context_id IS NULL`, the new select `IS NOT NULL`) Request insert usable inside `DbExecuteAtomic`; `requests_to_complete` and completion filters accept auth-context requests without a retired JID.

## 2. Triggers
- [ ] 2.1 Revoke: one `DbExecuteAtomic` that inserts the request (`INSERT ... SELECT` joining `sessions` and the grant) and then deletes session and grant.
- [ ] 2.2 Logout and the expiry janitor record the request in the same atomic write (inside `delete_session`) for sessions that have a grant row; never for `native_resume_only` rows. Logout reports failure when the session read or the delete fails instead of returning 204. Expiry deletes in bounded batches, each paired with its inserts.
- [ ] 2.3 The session janitor prunes old auth-context requests with `prune_session_endings` (2 day retention); correct the docs that say serving processes delete nothing.

## 3. Registry
- [ ] 3.1 Set the auth context and the grant marker (a join to the grant row at authentication) on `ConnectionEntry` before `register_route` so a replica can list a login's bound streams.
- [ ] 3.2 New stream-end origin yielding `<not-authorized/>`; update `is_terminal`, `is_transfer`, `force_detach_close`, `force_detach_cause` and the `connection.rs` matches.

## 4. Replica routine
- [ ] 4.1 Ending routine by auth context: close bound streams; end detached sessions via `detached_sessions_of_account`, `replace_session` and `settle_terminal_session`. Promote unacked stanzas of detached and bound sessions, broadcast unavailable presence, leave rooms. No offline-store discard, no retired-account entry.
- [ ] 4.2 Completion criteria filter by auth context so the owner's detached sessions do not keep the request pending.
- [ ] 4.3 Pass robustness: continue past per-request errors, bounded concurrency across tenants; keep retirement requests in their own loop; give auth-context requests their own loop, select and limit; run requests concurrently including within one tenant.

## 5. Bind and resume
- [ ] 5.1 Read the marker in the authentication validation query; a zero-row `touch_session` fails the authentication with `invalid_token`, storage errors stay `ServerError`.
- [ ] 5.2 Checked logins only: read the principal before `prepare_socket_bind` and before Bind 2 clears offline rows; refuse with a `<not-authorized/>` stream error and close; storage error gives `<internal-server-error/>`.
- [ ] 5.3 Read it again after publication; retire the binding and close if gone.
- [ ] 5.4 Resume: resolve the presented principal's context before `request_validated_local_resume` detaches anyone, refuse with `<failed/>`; assert the presented context (grant logins) and always the stored context inside `resume_in_write` (SCRAM unchanged), and re-read the presented context after the resume's route is published, terminating the stream and settling the session as terminal if gone (tested with the request already acknowledged). The assertion SQL is shared, not duplicated, between `waddle-server` and `waddle-sm`.
- [ ] 5.5 Add an auth-context predicate inside `replace_session`'s write.

## 6. Tests and measurement
- [ ] 6.1 Revoke closes the revoked client's bound stream; leaves the owner's stream, an owner session on the same resource, and another grant's stream open; offline messages intact.
- [ ] 6.2 At the 1,024 open-database cap: idle pass p99 under 250 ms; with a 1,000-request bulk expiry, a Delete User still completes within 20 s. More than 64 pending, including stuck, requests are in the test.
- [ ] 6.3 Two states over one pool: the stream on the other state ends on its next pass.
- [ ] 6.4 Logout with an OAuth access token, and expiry, end the stream; a later revoke is not needed.
- [ ] 6.5 Two-stream resume: stream B, authenticated before the revoke, resumes A's previd after it: `<failed/>`; also with a revoked presented context.
- [ ] 6.6 A grant stream authenticated before the revoke binds after it, including on the owner's resource name (resource-bind IQ): stream error and close, the owner's stream and offline rows untouched; also after more than 24 hours. A SCRAM login whose session row failed to persist still binds. A revoke between OAUTHBEARER validation and the touch fails authentication with `invalid_token`. Bind 2: test the mid-exchange race.
- [ ] 6.10 A stream with a revoked login resumes another login's previd: `<failed/>`, the live owner of that session is not detached, and a revoke landing before the commit rolls the resume back without overwriting the stored principal. A live login resuming between the scan and `replace_session` keeps its session. A resume that commits, then a revoke before the pass reads detached sessions, still ends the stream. A revoke of the stored login between the resolve and the commit never yields `<resumed/>` to another login. A SCRAM login whose row failed to persist resumes as today.
- [ ] 6.7 Detached session of the revoked login: stanzas promoted, unavailable presence and room departure.
- [ ] 6.8 Crash after the commit and before the poll: restart ends it (departure best effort).
- [ ] 6.9 A failed request insert rolls the delete back and logout reports it; a failing acknowledgement for one tenant does not delay another; a bulk expiry does not delay a Delete User request.

## 7. Docs and rollout
- [ ] 7.1 `docs/operations/server-metrics.md`, `docs/operations/account-retirement.md` (including that the ledger is read in every served database, not only the deployment database), ADR-0022 version table (backfilled to v22), a v22 section in `docs/operations/tenant-calls.md`, `docs/xep-conformance-audit.md`, an operator note for a request that does not complete.
- [ ] 7.4 Build and test the metrics and a staged alert rule (`rules/staged`): revocation counters (not the retirement ones), revoke-to-completion latency, an incomplete-requests gauge counted in the pass (kept until the stream is gone; tested with a stream that never closes, across the 24 hour window), with no tenant, JID or auth-context labels.
- [ ] 7.2 Rollout plan: suspend rollout, verified backup, migration runbook, stated rollback limits.
- [ ] 7.3 Follow-up issue for push registrations.
- [ ] 7.5 Promote the staged alert rule out of `rules/staged` once its series is confirmed in production, so it alerts somebody.

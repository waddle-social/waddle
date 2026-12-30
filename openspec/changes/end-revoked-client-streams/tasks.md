## 1. Ledger
- [ ] 1.1 Add a nullable `auth_context_id` to `account_session_ending_requests`; bump `TENANT_SCHEMA_VERSION` and add the migration.
- [ ] 1.2 `request_session_ending_for_context`, usable inside a write transaction.
- [ ] 1.3 `requests_to_complete` returns auth-context requests without requiring a retired JID.

## 2. Revoke
- [ ] 2.1 `OAuthGrantStore::revoke` reads the auth context, then deletes the session and grant and inserts the request in one write transaction.
- [ ] 2.2 Revoke calls `prune_session_endings` (rate-limited) so tenants without Delete User do not accumulate rows.

## 3. Replica
- [ ] 3.1 A routine that ends live streams and detached SM sessions by auth context only: no offline-store discard, no retired-account entry.
- [ ] 3.2 End streams with `<not-authorized/>` through the force-detach path.
- [ ] 3.3 A revoked-context set: refuse bind and resume of a revoked auth context; re-sweep streams that bound while the request was taken up.
- [ ] 3.4 Resume of a revoked context answers `<failed/>`.
- [ ] 3.5 Counter `waddle.client_revocation.streams_closed`.

## 4. Tests
- [ ] 4.1 Revoke closes the revoked client's stream, and leaves the owner's other stream, an owner stream rebinding the same resource, and another grant's stream open.
- [ ] 4.2 Two-replica: the stream on the other replica closes within the poll interval in the normal case.
- [ ] 4.3 A stream authenticated before the revoke, detached, then resumes after: `<failed/>`.
- [ ] 4.4 A bind racing the revoke does not survive.
- [ ] 4.5 The owner's offline messages are intact after a revoke.
- [ ] 4.6 With all replicas stopped, a replica started within the window ends the leftovers.
- [ ] 4.7 A failed request insert rolls the revoke back.

## 5. Docs
- [ ] 5.1 Update the `docs/xep-conformance-audit.md` row for 0494.

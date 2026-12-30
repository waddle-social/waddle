## 1. Ledger
- [ ] 1.1 Add a nullable `session_id` to `account_session_ending_requests` (all schema paths) and `request_session_ending_for_session`.
- [ ] 1.2 `requests_to_complete` returns session requests without requiring a retired JID.

## 2. Revoke
- [ ] 2.1 `OAuthGrantStore::revoke` records the request after both deletes; failure to record is logged and does not undo the revoke.

## 3. Replica
- [ ] 3.1 Select live streams and detached SM sessions by session id.
- [ ] 3.2 End them with `<not-authorized/>` through the existing force-detach path; do not add the account to the retired set.
- [ ] 3.3 Refuse a resume of a revoked session id.
- [ ] 3.4 Counter `waddle.client_revocation.streams_closed`.

## 4. Tests
- [ ] 4.1 Integration: revoke closes the revoked client's stream and leaves the owner's other stream and another grant's stream open.
- [ ] 4.2 Two-replica test: the stream on the other replica closes within the poll interval.
- [ ] 4.3 Resume of a detached session of the revoked grant is refused.
- [ ] 4.4 A bind racing the revoke does not survive.

## 5. Docs
- [ ] 5.1 Update `docs/xep-conformance-audit.md` row for 0494.

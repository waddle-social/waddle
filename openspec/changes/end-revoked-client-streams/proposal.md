## Why

XEP-0494 lets an account owner revoke a third-party client's access "so that an application or entity can no longer access their account", and its Security Considerations say the server MUST keep the client listing an accurate representation of what has access. Waddle deletes the grant and its session row, so the revoked client disappears from the list while its already-open stream keeps working.

Once the session row is gone, sending an ordinary local message fails (the ingress commit asserts the row; a stream that cannot resume is closed with `<not-authorized/>`, a resumable one has the message dropped silently). Everything else that does not pass that check stays open: receiving, presence, room joins, IQ and pubsub, and message forms that bypass ingress. Push registrations and a few already-issued tokens also outlive the revoke (see Residual access in design.md).

XEP-0494 does not say how fast streams must end, so the timing and the scope are product decisions. Leaving the list and the stream disagreeing indefinitely is hard to defend.

A grant's session can also vanish without a revoke: `POST /api/auth/logout` accepts any session id, including an OAuth access token, and the expiry janitor deletes expired sessions. Today that drops the grant from the list, leaves the stream open, and makes a later revoke return item-not-found.

## What Changes

- When the session row of an OAuth grant is deleted by any path (revoke, logout, expiry), the server ends every bound stream and detached stream-management session of that login, on whichever replica holds it.
- The request is recorded in the existing per-tenant session-ending ledger in the same atomic write as the delete, and taken up by the replica poll that already runs.
- A stream that authenticated before the delete cannot bind or resume after it.
- Nothing is added per tenant in Kubernetes and no store is added. One nullable ledger column, one tenant schema version bump (21 to 22).

## Capabilities

### New Capabilities
- `client-access-revocation`: what happens to a client's open connections when its grant's session ends.

### Modified Capabilities
None. No capability specs exist in `openspec/specs/` yet.

## Impact

- `waddle-server`: `auth/oauth_grants.rs`, the session store's delete operations, the session janitor, `auth/session_endings.rs`, `server/account_session_endings.rs`, `server/routes/websocket/account_retirement.rs`, `registration.rs`.
- `waddle-sm`: `resume_in_write` and `replace_session` gain the context assertions.
- `waddle-xmpp`: the connection registry must expose each binding's auth context; a new stream-end origin that yields `<not-authorized/>`.
- `waddle-tenancy`: schema 21 to 22, baseline, fixture, migration. Rollout is irreversible per tenant (design.md).
- Docs: `docs/operations/tenant-calls.md` (v22), `docs/operations/server-metrics.md`, `docs/operations/account-retirement.md`, ADR-0022 version table, `docs/xep-conformance-audit.md`.
- No wire-format change beyond the stream and bind errors named in the spec. No new namespace.
- Depends on the revoked-grant fix (#3762, now in main).

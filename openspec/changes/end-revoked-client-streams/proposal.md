## Why

XEP-0494 lets an account owner revoke a third-party client's access "so that an application or entity can no longer access their account". Waddle deletes the grant and its session row, and (with the revoked-grant fix) refuses that client's account-management requests. The client's already-open stream is not closed. It keeps its cached session and can keep sending and receiving messages, joining rooms and publishing until it disconnects, which for a healthy connection can be days.

Once the grant's session row is gone, sending ordinary local messages already fails: the ingress commit asserts the session row, and a stream that cannot resume is closed with `<not-authorized/>` (a resumable stream has the message dropped silently and stays open). What stays open is everything that does not pass that check: receiving, presence, room joins, IQ and pubsub, and messages that bypass ingress (co-hosted and voice forms). The stream also stays connected, so the revoked client still sees the owner's traffic.

The XEP does not require closing the stream, so this is a product decision rather than a conformance bug. An owner who taps "revoke" because a token leaked expects the leak to stop.

## What Changes

- Revoking a grant ends every live stream that authenticated with that grant's login (its auth context), on whichever replica holds it, with `<not-authorized/>`.
- Stream-management sessions of the revoked session that are waiting for a resume are ended the same way, and a resume of one is refused.
- Revocation is recorded in the existing per-account-database session-ending ledger as an auth-context-scoped request, taken up by the replicas through the poll they already run. Nothing is added per tenant in Kubernetes and no store is added.
- Revoking one grant never touches the owner's other sessions or other grants.

## Capabilities

### New Capabilities
- `client-access-revocation`: what happens to a client's open connections when its access is revoked.

### Modified Capabilities
None. No capability specs exist in `openspec/specs/` yet.

## Impact

- `waddle-server`: `auth/oauth_grants.rs` (revoke records the request), `auth/session_endings.rs` and `server/account_session_endings.rs` (session-scoped requests), `server/routes/websocket/account_retirement.rs` (select streams by session id).
- One new nullable column on the ledger's request table (design picks the column), which needs a tenant schema version bump and migration (`waddle-tenancy/src/tenant_schema.rs`).
- Depends on PR 3762 (revoked-grant handling in `client_access.rs`) being in `main`.
- No wire-format change. No new namespace. XEP-0494 is unchanged.

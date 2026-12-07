# Durable call-to-SFU binding (#3302)

The owning tenant is selected from the canonical call ID, not a participant's
home. A call incarnation and its SFU identity must be durable before a token is
published; later removal, reconciliation, and teardown use the same identity,
not the tenant's current manifest. This implements decision 7 in ADR-0023 and
provides the transaction boundary for #1569.

## Plan

1. Define tenant-local SFU generation descriptors and call incarnation bindings.
   Bind a call only once under the tenant write transaction, retain the old
   binding for delayed actions, and compare-and-set by incarnation on end.
   Store only non-secret provider descriptors and validated secret references.
2. Preserve a running LiveKit registry across same-endpoint credential
   rotation; replacement of the endpoint is a separate SFU incarnation.
3. Route admitted operations using the authoritative durable binding. Rehydrate
   retained providers before serving calls; never route an unavailable old
   provider's bound call to a new provider. Fence reconciliation and teardown
   against reuse of the call name. Bind only after authorization, not on an
   unvalidated stanza or a provider report.
4. Durably mark retired providers draining, retain their credential references,
   and terminate remaining calls after a configurable deadline with a reason.
   Reconcile provider-confirmed termination and retry failed actions without
   releasing the binding early. Credential references must remain available
   through drain; no raw secret belongs in the tenant database.
5. Verify rotation, change, removal, disable, restart recovery, call-name reuse,
   and rollback through the public storage and routing seams.

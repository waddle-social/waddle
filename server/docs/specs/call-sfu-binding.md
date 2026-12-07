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

## Implemented seams and remaining integration

The tenant DB schema stores provider descriptors and call incarnations; its
caller-owned transaction API is suitable for an audit append in #1569. The
authority adapter commits a binding before projecting it into `SfuRouter`,
rehydrates existing bindings and reserves unavailable providers without
falling back to the current endpoint. The provider's same-endpoint credential
rotation is independently wired through validated routing-table publication
and full resyncs. Registry state and existing admin executors survive rotation.

The authority adapter is not yet installed in the production Jingle lifecycle.
`IqHandler` is a pure synchronous boundary by design: admitting a durable
binding requires an explicit async continuation after the authorization and
rate-limit checks, not a blocking database call in the dispatcher. The current
Muji preparation ordering (#3297) must be corrected before creating durable
reservations; existing-action paths must resolve the owning tenant binding
before any provider work. The legacy unbound router still follows the current
manifest until those paths are connected. Do not enable the projection only
for selected action paths, because that leaves an unaudited routing gap.

Production drain also needs a durable ending fence and a provider-confirmed
termination with the original incarnation, including a binding ID on delayed
teardown intents. The store provides deadlines, refusal of new token
admissions at the deadline and compare-and-set terminal reasons; a timer must
not treat due-list observation as permission to delete a potentially reactivated
provider's room. The adapter requires the caller to supply absolute deadlines;
deployment configuration and the force-drain worker are pending.

Retained dedicated provider descriptors contain only tenant-local file names;
their old credentials must remain mounted until their calls and teardown work
finish. A shared SFU configured solely through the current environment has no
historical credential reference after replacement across a restart. Recovery
marks unavailable bindings explicitly rather than routing them to the new SFU;
the retained shared credential configuration must be supplied by the deployment
before that scenario can be supported.

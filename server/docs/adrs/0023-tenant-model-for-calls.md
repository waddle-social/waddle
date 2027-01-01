# ADR-0023: Tenant model for calls

Status: accepted (2026-12-06)

Decided in [#3275](https://github.com/waddle-social/waddle/issues/3275), part
of the map [#3268](https://github.com/waddle-social/waddle/issues/3268).
Replaces the open question in #2101 and the per-tenant-keys plan in #1514.
Terms are defined in `CONTEXT.md` under "Calls and tenancy".

## Context

One server hosts many tenants (tenant = XMPP domain). #3195, #3197, #3198 and
#3200 gave calls a per-tenant policy, webhook routing by tenant and an optional
dedicated SFU per tenant. They left open who governs a call when participants
come from more than one tenant, how far a dedicated SFU is trusted, and what
the shared SFU guarantees. The as-built state and its gaps are in
`docs/research/call-tenancy-as-built-2026-12.md` on the branch
`research/call-tenancy-as-built-2026-12`.

## Decision

1. **The owning tenant governs the whole call.** A room call is owned by the
   tenant that runs the room's MUC service. A 1:1 call is owned by the
   initiator's tenant. The owner's SFU carries the media; the owner's calls
   policy, quota, token lifetime and TURN relay apply to every participant,
   visitors included. A participant's home tenant has no say and bears no cost.
2. **1:1 ownership is asymmetric on purpose.** A user of a tenant without calls
   can be called by a user of a tenant with calls, and cannot start a call.
   Ownership never moves during a call.
3. **A tenant may run its own dedicated SFU, and it is untrusted outside its
   tenant.** Whatever a dedicated SFU reports (webhooks, room listings,
   reconcile results) is accepted only for calls its tenant owns; anything else
   is dropped and counted. Media, recordings and captions on a tenant-run SFU
   are outside our retention and residency guarantees.
4. **The shared SFU is optional.** A tenant has calls when it has a usable SFU:
   its own, or the shared one where the deployment has one. A tenant without
   calls advertises no call service. There is no deployment-wide switch.
5. **One API key pair per SFU.** There are no per-tenant keys on the shared
   SFU: LiveKit does not bind a key to rooms, so they would attribute without
   isolating. Isolation on the shared SFU is the server's job at token mint:
   one mint path, room-scoped tokens only, covered by a cross-tenant test
   suite. A tenant that needs a hard boundary runs a dedicated SFU.
6. **A webhook is attributed SFU first, tenant second.** The signing key names
   the SFU, and the event is verified with that SFU's secret. For a dedicated
   SFU the tenant is its owner. For the shared SFU the tenant comes from the
   room named in the verified event. An event that names no room is
   acknowledged, counted and dropped. Nothing runs against a default tenant.
   Key names are unique across a deployment.
7. **A call stays bound to the SFU it started on until it ends.** The binding
   is recorded in the owning tenant's database when the call starts, and every
   later action for the call follows it. A changed, removed or disabled SFU
   takes no new calls and drains its existing ones, up to a configurable
   maximum, after which remaining calls are ended with a stated reason. Secret
   rotation on the same SFU is not a change of SFU.
8. **A calls quota is per tenant across the whole deployment.** The room limit
   is enforced when the call binding is written, so calls started at the same
   instant cannot exceed it. A call nobody has joined stops counting after two
   minutes but is not ended, so a late join can exceed it. The participant limit
   is bounded: counted from shared state and capped on the SFU. Limits are set
   per tenant, with a deployment-wide default for tenants that set none. Rate
   limits and pending-invite budgets are process protections, not quotas.

## Alternatives rejected

- **Both tenants must allow a call.** Lets a tenant keep its users out of all
  calls, at the cost of two policies on every join and no single owner.
- **Per-tenant API keys on the shared SFU.** No isolation gained; more secrets
  to rotate.
- **Dedicated SFUs run only by us.** The manifest already lets a tenant bring
  one; trusting it would leave that unenforced.
- **Mandatory shared SFU.** Simpler, but a single-tenant deployment with its
  own SFU would configure it twice and depend on an SFU it never uses.
- **Route live calls by the current manifest.** Removals and teardown can then
  reach an SFU that does not hold the media.
- **Approximate quotas.** A limit that scales with the replica count cannot be
  sold or sized against.

## Consequences

- The call path needs: teardown intents written to the owning tenant's
  database; a tenant check wherever an SFU's word enters the server and before
  any SFU registration; the MUC service address taken from configuration;
  per-SFU token and TURN lifetimes; call handlers that register without a
  shared SFU; discovery that reflects per-tenant availability; the cross-tenant
  test suite.
- Clients must ring for an incoming call even when their own tenant has no
  call service, and must tell "call full" and "tenant at its limit" apart from
  a generic failure.
- Nothing here blocks a later SOC 2 or HIPAA effort. Both accept logical
  isolation on shared infrastructure; both need call audit events, recording
  access control with retention, and secret rotation, which remain backlog
  work.
- Whether calls across tenants are switched on, and what a visitor may do, is
  decided separately (#3277).

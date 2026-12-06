# What a call in a room on another tenant needs

Research for [#3272](https://github.com/waddle-social/waddle/issues/3272), part of the
wayfinder map [#3268](https://github.com/waddle-social/waddle/issues/3268).
Read against `main` at `88996e60c` on 2026-12-06.

This document lists what exists, what is missing and the options. It does not choose.

## How to read the evidence marks

- **[code]**: read in the source at the commit above. Nothing here was run.
- **[test]**: an existing test asserts it (the test was read, not run).
- **[xep]**: read in the specification text in `./xeps`.
- **[doc]**: stated by a repository document, not re-checked in code.
- **[inferred]**: follows from what was read, but no single place states it.

Paths are relative to `server/crates/` unless they start with `docs/`, `server/docs/` or `chat/`.

## Terms

- **Home tenant (A)**: the tenant of the account that wants to join.
- **Room tenant (B)**: the tenant whose MUC service hosts the room.
- **Co-hosted**: A and B are tenants of the same server process.
- **Remote**: B is another server, reached over S2S.
- **Mixer**: the group-call service at `calls.<tenant domain>`, the responder of a Muji session.

## Summary

1. The SFU side is already keyed by the room, not by the joiner. Routing to an SFU, the
   webhook, teardown and reconciliation all work from the room name and accept a
   participant with any JID.
2. The XMPP side stops the call in four places: discovery, reachability of the mixer, the
   mixer's own address and room checks, and the calls policy.
3. A guest's in-call presence is dropped before the room sees it, and a guest gets TURN
   credentials from its home tenant, not from the room's SFU.
4. The ticket names `is_local_jingle_peer` as the refusal. For another tenant's mixer that
   check is not what answers today: the request is answered earlier, by the co-hosted
   route (`service-unavailable`) or by the S2S route.
5. No XEP read here forbids a Jingle session with a mixer on another domain. No XEP read
   here defines how a mixer is discovered or how a server mixer takes part in Muji; those
   parts are Waddle's own profile today.

## The path today, co-hosted tenants

`alice@a.example/web` wants to join the call in `lounge@muc.b.example`. Both tenants are
on one process.

### 1. Joining the room

Works when the room's `federated` setting is on. A's account is a remote principal to B,
seated under its full JID, with member-level grants and never moderation. **[code]**
`waddle-server/src/server/routes/websocket/co_hosted.rs` (module documentation and
`offer`). **[test]** `waddle-server/tests/it/co_hosted_tenant_federation.rs`
(`a_guest_joins_a_federated_room_under_its_own_address`, `a_guest_is_never_given_moderation`).

### 2. Mixer discovery

- The client asks the room's host for its mixer. The host is the MUC domain without its
  first label (`muc.b.example` gives `b.example`), and it must list the room's MUC service.
  There is no fallback; with no mixer found the call UI is hidden. **[code]**
  `waddle-xmpp-client/src/discovery/services.rs` (`room_service_host`,
  `lists_room_service`, `resolve_room_call_service`). **[doc]** PR #2938.
- B's server domain lists only its MUC and Spaces services to an account of another
  tenant. **[code]** `co_hosted.rs`, `offer`, the `ServerDiscoItems` arm. **[test]**
  `another_tenants_server_domain_answers_as_to_a_remote_peer`.
- `disco#info` to `calls.b.example` itself is refused with `service-unavailable`: the
  mixer is classified as `ServedService::CallsMixer` and falls under
  `Refusal::NotEnabled`. **[code]** `waddle-server/src/s2s/route/reach.rs`,
  `waddle-server/src/server/routes/websocket/state.rs` (`served_domains`).

Result: no mixer is resolved, and the client never sends a call request.

### 3. Jingle and Muji routing

If a client sent the request anyway, there are two addresses it could use.

**To the room's mixer, `calls.b.example`.** The IQ dispatcher checks for a co-hosted
target before any namespace handler runs. The mixer is not an enabled service for a remote
principal, so the answer is `service-unavailable`. The Jingle handler is never reached.
**[code]** `waddle-server/src/server/routes/websocket/handlers/iq/dispatch.rs`
(`handle_iq_with_conn_state`, the `co_hosted_target` block), `reach.rs`.

**To the home mixer, `calls.a.example`, with `<muji room='lounge@muc.b.example'/>`.**
The request reaches the Jingle handler of A. The handler requires the room to be on
`muc.<A's domain>` and answers `bad-request` otherwise. **[code]**
`waddle-xmpp/src/protocol/handlers/jingle/implementation.rs` (`handle_muji_jingle`,
`is_local_muji_room`). The calls policy would refuse it too, see step 5.

`is_local_jingle_peer` (same file) answers `feature-not-implemented` when the peer is
neither on the sender's own domain nor the sender's own mixer. Because of the dispatch
order above, a co-hosted or remote address does not get that far. **[code]** The check
still matters as the place that would have to change if the home mixer were to accept
requests for other tenants.

### 4. Which SFU

The SFU is chosen by the room name alone: a MUC room on `muc.<tenant>` goes to that
tenant's dedicated SFU if it has one, else to the shared SFU. The joiner's tenant plays no
part. **[code]** `waddle-sfu/src/router.rs` (`SfuRouter::service`,
`DedicatedSfus::for_room`), `waddle-sfu/src/tenant_calls.rs` (`CallRoomOwner::parse`).
**[doc]** `docs/operations/tenant-calls.md`.

So a call in B's room would land on B's SFU for every participant, which is what keeps a
call from being split across SFUs.

### 5. Calls policy and quota

The policy applied at the mint is the one of the **connection's** tenant, with that
tenant's domain: `ctx.calls.authorize(sfu, ctx.domain, call_id, identity)`. **[code]**
`jingle/implementation.rs` (`handle_muji_session_initiate`),
`waddle-server/src/server/routes/websocket/handlers/iq/sans_io.rs`
(`calls: conn_state.tenant.calls()`).

`TenantCallsPolicy::authorize` refuses a room that is not on the given tenant's domain
with `ForeignRoom`, which becomes `forbidden`. **[code]** `tenant_calls.rs`. **[doc]**
`tenant-calls.md` ("Room belongs to another tenant's domain").

So today A's policy is consulted, and it refuses any room of B. B's policy (`enabled`,
`maxConcurrentRooms`, `maxParticipantsPerRoom`, `tokenTtlSeconds`) is never consulted for
a guest. Nothing in the policy describes guests.

### 6. Authorization to join the call

The Muji gate in the WebSocket layer decides from the room actor: the sender must be a
current occupant, its voice decides the media capabilities, and a host-grant check for
`send_message` runs with `PrincipalEvidence::NoStream`. **[code]**
`handlers/iq/jingle_muji_gate.rs` (`verify_room_membership`,
`host_grant_call_participation`). The gate asks the room actor for the occupant by full JID. A guest is
seated under its full JID, so the occupancy question can be answered for it.
**[inferred]** The evidence value passed to the host-grant check is the one for a local
session; a guest elsewhere carries `StreamEvidence::co_hosted`.

### 7. Token mint

The token is minted by the SFU that the room name selects (step 4): the issuer is that
SFU's key, the URL is that SFU's URL, the identity is the participant's full JID, the
room is the room JID. **[code]** `router.rs` (`issue_join_token_with_session_ttl`).
**[doc]** `tenant-calls.md`, "What runs on the dedicated SFU". Nothing in the mint
requires the identity to be on the room's domain. **[inferred]**

The transport that carries the token is `urn:waddle:transports:livekit:0`, a Waddle
namespace. **[doc]** `server/capabilities.toml`.

### 8. TURN and XEP-0215

- Credentials are issued by the SFU of the **requester's account**, not of the room.
  **[code]** `router.rs` (`issue_turn_credentials` uses `account_service`),
  `waddle-xmpp/src/protocol/handlers/extdisco.rs`.
- A query to B's server domain is refused: only discovery and ping are answered there for
  another tenant. **[code]** `reach.rs`. **[test]**
  `another_tenants_server_domain_answers_as_to_a_remote_peer` (the refused `set`).
- The web client passes the XEP-0215 list to LiveKit as the authoritative ICE server list.
  **[code]** `chat/src/lib/calls/engine.ts` (the `rtcConfig` comments).

So a guest in a call on B's SFU would use the TURN service of A, or the shared one. When
both tenants use the shared SFU and TURN this is the same service. When either has a
dedicated SFU it is not, and `tenant-calls.md` states that a tenant must not be handed
credentials for another tenant's relay.

### 9. In-call presence

XEP-0272 has each participant announce itself with a `<muji/>` element in its MUC
presence. Waddle's room stores it per occupant and replays it to later joiners. **[code]**
`handlers/presence/muc_update.rs`.

A guest's presence is rebuilt from an allowlist before the room sees it: availability,
entity capabilities and the bare `muc` element. `<muji/>` is not on the list. **[code]**
`waddle-server/src/server/routes/websocket/s2s_rooms.rs` (`reduced_presence`). The module
documentation names calls among the extensions that are dropped.

So even with a token, a guest would not appear as in the call to the other occupants.
Whether the room's presence **to** a guest carries the other occupants' `<muji/>` was not
checked.

### 10. Webhook

Deliveries are routed to a tenant by the room name, and verified with that tenant's
secret. The participant identity is parsed as a full JID with no condition on its domain.
On join, the grants are re-asserted from the room's current occupancy and voice; a
participant that is not an occupant is evicted. **[code]**
`waddle-server/src/server/routes/livekit_webhook.rs` (tenant selection near the top,
`register_participant_from_join`, `reassert_voice_grants_on_join`,
`process_participant_left_for_identity`). **[doc]** `tenant-calls.md`, "Webhook routing".

A guest that is seated in the room would therefore be handled like any occupant, by B's
runtime and B's ledger. **[inferred]**

### 11. Teardown

- The registry is keyed by call id (the room JID) and identity (the full JID). Unregister
  and reconciliation go to the SFU the room selects. **[code]** `router.rs`,
  `waddle-server/src/server/routes/websocket/muc_call_sfu.rs`.
- The mixer's session map is keyed by full JID and `sid`, with no domain condition.
  **[code]** `jingle/implementation.rs` (`mixer_sessions`).
- A guest's connection cleanup leaves every room of the process that seats it.
  **[code]** `co_hosted.rs`, module documentation. That the leave is mirrored to the SFU
  for a guest in the same way as for a local occupant is **[inferred]**, not traced.
- The co-hosted route does not reach a room that another replica holds. **[code]**
  `co_hosted.rs`, "Limits". The Muji relay to the replica that owns a room exists only for
  local sessions (`sans_io.rs`, `relay_muji_to_room_owner`).

## The path today, remote servers over S2S

### A local account and a room on a remote server

- Joining the remote room works through outbound MUC when S2S is enabled. **[doc]**
  `server/docs/planning/s2s-routing-2047.md`, "Outbound MUC".
- A client IQ request to an unserved domain is offered to the S2S route before any
  namespace handler, with no filter on the namespace. A Jingle `session-initiate` to
  `calls.remote.example` would therefore leave over S2S, or be answered
  `remote-server-not-found` when S2S is off. **[code]** `handlers/iq/dispatch.rs`
  (`destination.unserved()`), `handlers/iq/destination_route.rs`
  (`route_unserved_request`). **[doc]** `s2s-routing-2047.md`, "Egress".
- The reply to that request (an IQ `result` or `error`) comes back as a correlated
  response. **[doc]** `s2s-routing-2047.md`, reachability table.
- A Muji responder then sends `session-accept` as a new IQ `set`. An inbound IQ request to
  a local full JID is admitted only from a requester the account shares presence with, or
  from a remote room the resource occupies. A mixer at `calls.remote.example` is neither,
  so the accept would be refused with `service-unavailable`. **[doc]** same table, row
  "Local account, full JID". **[inferred]** for the mixer case.

### A remote account and a room on this server

- A remote peer can open a stream only to the account, MUC and Spaces domains. The mixer
  domain is not among them, and is refused again by the router (`NotEnabled`). **[doc]**
  `s2s-routing-2047.md`, text after the reachability table. **[code]** `reach.rs`.
- Call signalling addressed to the MUC domain is refused (`Refusal::RoomRequest`).
  **[code]** `reach.rs`.
- ADR-0020 decision D10 enables only MUC, Spaces, discovery and ping for remote senders,
  and the federation plan lists "cross-domain calls, media and push" as out of scope.
  **[doc]** `server/docs/adrs/0020-independent-community-federation.md`,
  `docs/planning/federation-2047.md`.

### What differs from co-hosted

| Topic | Co-hosted | Remote |
| --- | --- | --- |
| Who authenticated the joiner | This process | The remote server, by `pkix` or dialback; ADR-0020 treats the two differently |
| Mixer address | Reached in-process, no DNS | `calls.<domain>` needs DNS, a certificate name and a place in the S2S local domains, unless the MUC domain is used |
| Loss of the joiner | Connection cleanup in this process | A lost stream ends the seat (`s2s-routing-2047.md`); the SFU side must follow |
| Rate limits | Per bare JID, in process | Also per remote domain |
| Media transport | Both sides are Waddle | Only a Waddle client understands `urn:waddle:transports:livekit:0` |
| TURN | May be the same shared service | Never the same service |
| Client reaches the SFU | Same deployment | The client must be allowed to open a WebSocket to another deployment's SFU URL (content security policy and similar were not checked) |

## What the specifications allow

**XEP-0166 Jingle.** A session is between an initiator and a responder, each a full JID;
nothing ties them to one domain. **[xep]** A responder that does not talk to unknown
entities MUST return `service-unavailable`; one that wants the request sent elsewhere
MUST return a `redirect` error carrying the other address. **[xep]** The `initiator`
attribute MAY differ from the IQ `from` "to handle certain interactions involving call
managers, soft switches, and media relays", with that usage "defined in other
specifications". **[xep]** The security section says sessions should be accepted "only
from known entities". **[xep]** Every action after `session-initiate` is identified by
`sid`. **[xep]**

**XEP-0272 Muji.** Participants announce themselves in MUC presence with `<muji/>`, then
open Jingle sessions "between the real JIDs of participants", marking each with
`<muji room='…'/>`. **[xep]** The receiver "SHOULD only assume that a Jingle
session-initiate belongs to a Muji conference if the sender is actually part of the
referenced MUC". **[xep]** To leave, the Muji information "MUST first be removed from the
participant's presence". **[xep]** Relays and mixers are mentioned as possible, "provided
by dedicated services or by other clients", with no protocol for finding or addressing
one. **[xep]** So a mixer as responder is permitted but not specified: its address, its
discovery and its disco identity are Waddle's profile. The room attribute may name a room
on any domain.

**XEP-0482 Call Invites.** An invite is a message with one child per way to join:
`<jingle sid='…' jid='…'/>`, where `jid` may be a mixer; `<external uri='…'/>`; and, per
XEP-0272, `<muji room='…'/>`. Other specifications may define further children. It also
defines `retract`, `accept`, `reject` and `left`. **[xep]** Waddle does not implement
XEP-0482. **[code]** No reference in the server or clients.

**XEP-0215 External Service Discovery.** The request goes "typically to its own server
but perhaps alternatively to a dedicated discovery service". The responder MAY answer
`forbidden` to a requester without permission. Credentials may be returned with an
`expires` attribute, or requested per service. **[xep]** So asking the room's server, or
its mixer, for TURN services is a conformant use, if that entity advertises
`urn:xmpp:extdisco:2`.

**XEP-0045 MUC.** A room MAY discard extension namespaces on presence and messages meant
for reflection, and SHOULD then let senders discover the allowed ones at the
`http://jabber.org/protocol/muc#traffic` disco node. **[xep]** So dropping a guest's
`<muji/>` is permitted, and so is allowing it.

**XEP-0030 Service Discovery.** The client rule "the room's host is the MUC domain without
its first label" is a Waddle convention, not something XEP-0030 defines. **[inferred]**
A non-Waddle server need not follow it.

## Gap list

Each gap applies to co-hosted tenants; the last column says what a remote server adds.

| # | Gap | Today | Remote adds |
| --- | --- | --- | --- |
| G1 | The mixer is not listed to askers of another tenant | Server-domain `disco#items` lists MUC and Spaces only | Same answer over S2S |
| G2 | The mixer does not describe itself to them | `disco#info` to the mixer is `service-unavailable` | The mixer domain is not an S2S local domain |
| G3 | The mixer is not reachable for call signalling | `Refusal::NotEnabled(CallsMixer)`; call signalling to the MUC domain is `Refusal::RoomRequest` | D10 of ADR-0020 must be extended; DNS and certificate for the mixer domain |
| G4 | The mixer's replies and `session-accept` have no route to a guest | The co-hosted route returns only direct answers | Inbound IQ `set` from a mixer to a local full JID is refused |
| G5 | The handler accepts only its own mixer address and its own tenant's rooms | `handle_muji_jingle`, `is_local_muji_room`, `is_local_jingle_peer` | Same |
| G6 | The calls policy is the joiner's tenant's and refuses foreign rooms | `ForeignRoom` | A remote joiner has no tenant here at all |
| G7 | No policy describes guests | Nothing says whether B admits guests to calls, or whether A lets its accounts join calls elsewhere | Same |
| G8 | Quota attribution for a guest is undefined | Limits count rooms and participants per room name, so a guest would count against B (**[inferred]**) | Same |
| G9 | The host-grant check passes local-session evidence | `PrincipalEvidence::NoStream` | Stream evidence (`pkix` or dialback) must be carried |
| G10 | TURN credentials come from the joiner's tenant | `account_service` | Never the room's TURN |
| G11 | A guest's `<muji/>` presence is dropped | `reduced_presence` | Same |
| G12 | A room on another replica is not reached for a guest | Co-hosted route limit; Muji relay is for local sessions | Same question for the S2S room host |
| G13 | Guest loss must reach the SFU | Inferred to work through the room leave, not traced | A lost stream ends the seat; the mirror to the SFU is not traced |
| G14 | Telemetry labels the joiner's tenant | Setup counters use the connection's tenant | A remote joiner has no label but `unknown` |
| G15 | Rate limits are per local bare JID | Session-initiate, terminate and TURN limiters | Per remote domain limits |
| G16 | No capability advertisement or test suite covers this | `capabilities.toml` lists calls as single-domain | `server/AGENTS.md` requires a dedicated suite for any advertised behaviour |
| G17 | The media transport is Waddle's own | Fine between Waddle clients | A non-Waddle client cannot join; this cannot be fixed at the signalling level |
| G18 | Clients find a room's mixer by a naming convention | Works for Waddle deployments | A server with another layout is not found |

Not a gap: SFU selection, token minting, webhook routing and verification, the delivery
ledger, registry teardown and reconciliation are already decided by the room.

## Options

Options are grouped by the decision they belong to. Options in different groups combine.

### A. How a client finds the room's mixer

| Option | Shape | For | Against |
| --- | --- | --- | --- |
| A1. List the mixer in the server domain's `disco#items` and answer its `disco#info` for other tenants | XEP-0030, as for local askers | Clients already do this walk (PR #2938); no client change | All or nothing per tenant; depends on the naming convention (G18); adds a discoverable service for every remote asker |
| A2. Have the room name its mixer | A field in the room's `disco#info` extended form (XEP-0128). No registered field exists, so the field would be Waddle's | Per room; works for any domain layout; only answered for rooms that are visible to the asker | Client change; a Waddle-defined field |
| A3. XEP-0482 invite carrying `<jingle jid='mixer'/>` or `<muji room/>` | Official shape | Also gives ringing, accept, reject and left | Only for an invited user, not for someone who opens the room; XEP-0482 is not implemented at all |
| A4. No discovery: the client always asks its home mixer | See C3 | No discovery work | Reverses the direction of PR #2938 |

### B. Where the Muji request is addressed

| Option | Shape | For | Against |
| --- | --- | --- | --- |
| B1. The room tenant's mixer, `calls.b.example` | Jingle IQ between the guest's full JID and the mixer; XEP-0166 allows it | Same shape as local; what clients already send | Needs G3 and G4; for remote servers a new S2S domain, certificate and inbound rule |
| B2. The room JID, or an address under the MUC domain, as the focus | Jingle IQ to the room | The MUC domain is already reachable; an IQ from a room the resource occupies is already admitted inbound | Changes the local shape and every client; XEP-0272 itself notes IQ routing through a room is not guaranteed |
| B3. The home mixer, which obtains the token from the room's tenant | See C3 | The client talks only to its own server | See C3 |

### C. Who decides and mints

| Option | Shape | For | Against |
| --- | --- | --- | --- |
| C1. The room tenant decides from its own occupancy and mints | The existing gate, run for a remote principal with its stream evidence | The room's host stays the only authority, as for every other room action; matches "the sender is actually part of the referenced MUC" | Needs G5, G6, G9 |
| C2. As C1, and the home tenant's policy must also allow it | Two checks: A's `enabled` and B's policy | A tenant that turned calls off has them off everywhere | For co-hosted only; a remote home cannot be asked |
| C3. The home server asks on the account's behalf | In process for co-hosted. For remote, a server-to-server request: Jingle with `initiator` different from `from` (XEP-0166 allows it but leaves the usage to another specification) or a `urn:waddle:*` request | The room tenant sees one trusted asker per home | The room tenant must trust the home's assertion of identity and membership; the token passes through the home server; a new protocol for the remote case |

### D. Which policy and quota apply

| Option | For | Against |
| --- | --- | --- |
| D1. The room tenant's policy only; a guest counts like any participant | Simple; matches what the registry already counts | A tenant cannot keep seats for its own accounts |
| D2. D1 plus a guest switch and guest limits in `calls` (for example, guests allowed, most guests per room) | A tenant controls its exposure | New manifest and CRD fields; more cases |
| D3. A room-level setting, beside `federated` | The owner of a room decides | A new room configuration field and its client UI |
| D4. `federated` implies calls for guests | No new setting | Opening a room to guests silently opens its calls |

Open under every option: whether a home tenant with `enabled: false` blocks its accounts
elsewhere (C2), and which tenant label the setup metrics carry (G14).

### E. TURN credentials for a guest

| Option | Shape | For | Against |
| --- | --- | --- | --- |
| E1. The room's server or mixer answers XEP-0215 for a current call participant | `urn:xmpp:extdisco:2` to another entity, `forbidden` otherwise | Official shape; the room's SFU issues for its own relay | One more reachable request for remote principals; the client must ask per call, not per account |
| E2. Carry the ICE servers in the `session-accept` transport | An addition to `urn:waddle:transports:livekit:0` | No extra request and no extra reachable service; credentials exist only with a token | Waddle-only; duplicates XEP-0215; local calls would have two sources |
| E3. Keep the home tenant's TURN | No change | Already true | Relays one tenant's call through another tenant's relay; fails wherever that relay does not allow the room's SFU as peer; contradicts `tenant-calls.md` |
| E4. Pass no ICE list for a foreign room and use what the SFU itself offers | Client change only | No server change | Depends on each SFU's own TURN configuration, which was not checked |

### F. In-call presence of a guest

| Option | For | Against |
| --- | --- | --- |
| F1. Add `<muji/>` to the allowlist for remote occupants, validated | The XEP-0272 shape; the same roster code for everyone | A remote sender can claim to be in a call it is not in, unless the room checks the registry |
| F2. The room authors the in-call state from the SFU registry | Cannot be claimed falsely; the server already clears it on departure | Departs from XEP-0272, where the participant sends it; needs a decision on the element used |
| F3. Leave it dropped; clients read the participants from the SFU | No server change | Occupants who are not in the call cannot see who is |

Whichever is chosen, XEP-0045 suggests listing the allowed namespaces at the
`muc#traffic` node.

### G. Scope

| Option | For | Against |
| --- | --- | --- |
| G-a. Co-hosted tenants only | No DNS, certificate, or S2S rule change; one process authenticates both sides; ADR-0020 D10 stays as it is for remote servers | A room on a remote Waddle server still has no calls; the co-hosted route is documented as answering "exactly as an account of an independent server would", so this would be its first deliberate difference |
| G-b. Co-hosted first, remote Waddle servers later, with the same wire shape | The co-hosted work is not thrown away if the shape in B and E is one S2S can carry | The shape must be chosen with S2S in mind now |
| G-c. Both together | One design | Needs the ADR-0020 change, G4 for remote, and the stream-loss path, before anything ships |

Calls between a Waddle server and a non-Waddle server are outside all three: the media
transport is Waddle's own (G17).

## Adjacent, not covered

- 1:1 calls between accounts of two tenants. They depend on account-to-account traffic
  (ADR-0020 D7), which is refused today for co-hosted tenants (**[test]**
  `other_services_and_accounts_of_another_tenant_are_not_reached`).
- Guest join without an account (its own item on the map).
- Recording, captions and the other features on the map, for a call that has guests.

## Sources

- `server/crates/waddle-xmpp/src/protocol/handlers/jingle/implementation.rs`
- `server/crates/waddle-xmpp/src/protocol/handlers/extdisco.rs`
- `server/crates/waddle-sfu/src/router.rs`, `tenant_calls.rs`
- `server/crates/waddle-server/src/server/routes/websocket/co_hosted.rs`, `s2s_rooms.rs`, `muc_call_sfu.rs`, `state.rs`
- `server/crates/waddle-server/src/server/routes/websocket/handlers/iq/dispatch.rs`, `sans_io.rs`, `jingle_muji_gate.rs`, `destination_route.rs`
- `server/crates/waddle-server/src/server/routes/websocket/handlers/presence/muc_update.rs`
- `server/crates/waddle-server/src/server/routes/livekit_webhook.rs`
- `server/crates/waddle-server/src/s2s/route/reach.rs`, `server/crates/waddle-server/src/destination.rs`
- `server/crates/waddle-server/tests/it/co_hosted_tenant_federation.rs`
- `server/crates/waddle-xmpp-client/src/discovery/services.rs`
- `chat/src/lib/calls/engine.ts`
- `docs/operations/tenant-calls.md`, `docs/planning/federation-2047.md`
- `server/docs/planning/s2s-routing-2047.md`, `server/docs/adrs/0020-independent-community-federation.md`
- `server/capabilities.toml`
- `xeps/xep-0030.xml` (not re-read for this note), `xep-0045.xml`, `xep-0166.xml`, `xep-0215.xml`, `xep-0272.xml`, `xep-0482.xml`
- Issues #2927, #2047; pull requests #2938, #3195, #3197, #3200

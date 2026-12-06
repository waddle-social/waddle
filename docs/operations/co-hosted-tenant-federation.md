# Federation between tenants of one server

One `waddle-server` process can host several tenants, each its own XMPP
domain (`waddle.social`, `rawkode.chat`, …). This runbook covers how the
accounts of one tenant join rooms of another tenant **on the same process**,
for example `rawkode@rawkode.chat` in `chat@muc.waddle.social`. Federation
with independently operated servers is S2S and stays off
([federation rollout](federation-2047-rollout.md#activation-is-out-of-scope)).

## How it works

To every other tenant, an account is a remote principal, exactly as an
account of another server reached over S2S would be. A stanza that
`rawkode@rawkode.chat/web` sends to `chat@muc.waddle.social` is not
delivered as local traffic. It is handed to the same room host that serves
occupants arriving on an inbound S2S stream
(`server/crates/waddle-server/src/server/routes/websocket/co_hosted_rooms.rs`).
No network S2S, DNS or certificate is involved, because this process
authenticated the account itself.

- **Mutual consent.** Two tenants federate only when each lists the other in
  `spec.federation.peers` of its `WaddleTenant`. If either does not, the
  sender's home answers `remote-server-not-found`, as it does for any domain
  it has no route to.
- **Room opt-in.** A room is reached only while its `federated` setting
  (`{urn:waddle:roomconfig}federated`, "Federated" in room settings) is on.
  Any other room answers `item-not-found`, like a room that does not exist.
  A guest never creates a room.
- **The room's rules apply.** Bans and members-only are enforced, and member
  affiliations granted to the guest's bare JID are honoured. Owner, admin and
  moderator standing are never honoured for a guest: a peer tenant is not a
  trusted home (ADR-0020 D8), so the room refuses to grant them.
- **What the room's tenant learns.** The guest's full JID, its reduced
  presence (show, status, priority, caps) and the messages it sends to the
  room, the same as from any remote occupant. Only the room's own answers
  and traffic reach the guest. A guest's direct messages, presence and IQs
  addressed to the other tenant's accounts, server domain or other services
  (Spaces, upload, push) are not routed (`remote-server-not-found`).
  The same holds between tenants that do not federate, rooms included.
  A domain of another tenant of the process is never offered to S2S,
  whether S2S is enabled or not: it is answered as a domain with no route.
- **Advertisement.** The home server lists `urn:waddle:s2s:0` in its
  `disco#info` to the accounts of a tenant that federates with at least one
  other tenant. Clients then offer "Join a room on another server" and list
  remote rooms.
- **Leaving.** When the guest's connection ends, its cleanup removes it from
  every room of the process that seats it, the other tenant's included.

## Limits

- Only rooms of the default tenant (`WADDLE_DEFAULT_TENANT_ID`, on
  waddle-next `waddle.social`) host guests. A room of another tenant answers
  `service-unavailable`, because grant decisions are still made for the
  default tenant's account domain alone. Lifting this depends on tenant-scoped
  rooms and grants.
  The default tenant's own accounts are still shown `urn:waddle:s2s:0`
  (its room owners need the "Federated" setting), but their joins of a peer
  tenant's rooms answer `service-unavailable`.
- Withdrawing federation (removing a peer) stops every new request at
  once, but a guest already seated stays until it leaves or its connection
  ends. Its leave is still honoured. Nothing sweeps seated guests on reload.
- On a deployment with a PostgreSQL host-grant store, the grant attachment
  reads the federation peers from startup. After changing `federation.peers`
  there, restart the server, or guests' messages to rooms an enrolled scope
  manages are refused. waddle-next (Turso and OpenFGA) has no such store.
- A single replica, or clustering off, as on waddle-next. A room another
  replica holds is not reached through this path.
- A guest's display name reaches the room only once room presence carries
  server-stamped XEP-0172 nicknames. The reduced presence of a remote occupant
  drops a client's `<nick/>`.

## Enabling it for `rawkode.chat` and `waddle.social`

1. Add the peers to both tenants (in this repository:
   `infrastructure/waddle.cloud/gitops/waddle-next/waddletenant-*.yaml`):

   ```yaml
   # waddletenant-waddle-social.yaml
   spec:
     federation:
       peers:
         - rawkode.chat
   ---
   # waddletenant-rawkode-chat.yaml
   spec:
     federation:
       peers:
         - waddle.social
   ```

   The operator projects `federation` into the tenant manifest. The server
   reloads `/etc/waddle/tenants` within 5 s, without a restart.
2. Roll out an operator whose CRD knows `spec.federation`. Without it the API
   server prunes the field.
3. An owner of each room that should accept guests turns its "Federated"
   setting on (room settings, or a `muc#owner` form submitting
   `{urn:waddle:roomconfig}federated=1`).

No DNS record, certificate or S2S setting is needed for this. The
prerequisites below are needed only to federate with servers *outside* this
process.

## Federation with other servers (not done)

Real S2S for a tenant would need all of the following. None of it is
configured, and enabling S2S is the separate activation decision G22.

- `spec.s2s.enabled: true` on the `WaddleServer`, an `s2s.toml` ConfigMap
  (`spec.s2s.configMapName`), and a reachable TCP 5269 Service (`spec.s2s`
  `serviceType`/`externalIps`).
- For each domain that should federate, SRV records pointing at that
  listener. For example, for `rawkode.chat` at 51.159.109.202:

  ```text
  _xmpp-server._tcp.rawkode.chat.      3600 IN SRV 0 5 5269 xmpp.rawkode.chat.
  _xmpp-server._tcp.muc.rawkode.chat.  3600 IN SRV 0 5 5269 xmpp.rawkode.chat.
  xmpp.rawkode.chat.                   3600 IN A   51.159.109.202
  ```

  The same goes for `waddle.social` and `muc.waddle.social`.
- A certificate whose subjectAltName covers each S2S domain itself
  (`rawkode.chat`, `muc.rawkode.chat`, `spaces.rawkode.chat`). The operator
  issues one per tenant over delegated DNS-01 and the tenant never grants DNS
  access: [tenant domain onboarding](tenant-domain-onboarding.md).
- S2S itself is single-tenant today. `s2s.toml` `local_domains` must be
  served by the process's own `XmppConfig` (the default tenant), so
  `rawkode.chat` cannot be an S2S local domain yet. Admission also refuses a
  peer that is a local domain, so two tenants of one process can never be
  each other's S2S peers. That is why tenants of one process federate through
  the path above.

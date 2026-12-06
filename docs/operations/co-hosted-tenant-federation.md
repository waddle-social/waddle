# Federation between tenants of one server

One `waddle-server` process can host several tenants, each its own XMPP
domain (`waddle.social`, `rawkode.chat`, …). This runbook covers how the
accounts of one tenant reach another tenant **on the same process**, for
example `rawkode@rawkode.chat` browsing `waddle.social` or joining
`chat@muc.waddle.social`. Federation with independently operated servers is
S2S and stays off
([federation rollout](federation-2047-rollout.md#activation-is-out-of-scope)).

## How it works

To every other tenant, an account is a remote principal, and the other
tenants are remote servers, exactly as an account of another server reached
over S2S would see them. S2S runs in open admission mode, so no list of peers
is needed: any tenant of the process reaches any other. A stanza that
`rawkode@rawkode.chat/web` sends to the server domain, the Spaces service or
the MUC service of `waddle.social` is not delivered as local traffic. It goes
through the S2S router's own reachability decision and is answered by the same
handlers that serve a stanza arriving on an inbound S2S stream
(`server/crates/waddle-server/src/server/routes/websocket/co_hosted.rs`).
No network S2S, DNS or certificate is involved, because this process
authenticated the account itself.

- **Server domain.** `disco#info` answers the `server`/`im` identity and
  `disco#info`, as to a remote server. `disco#items` lists the MUC and Spaces
  services. A ping answers. A node of the server domain is `item-not-found`,
  and every other request is `service-unavailable`.
- **Spaces service.** Discovery, listing the Spaces open to other servers
  and their rooms, and the other reviewed operations are decided for the guest
  as for a remote principal. A Space is reached only while its `federated`
  setting is on, and is otherwise `item-not-found`.
- **Room opt-in.** A room is reached only while its `federated` setting
  (`{urn:waddle:roomconfig}federated`, "Federated" in room settings) is on.
  Any other room answers `item-not-found`, like a room that does not exist.
  A guest never creates a room.
- **The room's rules apply.** Bans and members-only are enforced, and member
  affiliations granted to the guest's bare JID are honoured. Owner, admin and
  moderator standing are never honoured for a guest: another tenant is not a
  trusted home (ADR-0020 D8), so the room refuses to grant them.
- **Other services.** Upload, push, the community and extension services and
  the call mixer are refused with `service-unavailable`, as to a remote
  principal.
- **What the other tenant learns.** The guest's full JID, its reduced
  presence (show, status, priority, caps) and the messages it sends to a
  room, the same as from any remote occupant. Only the other tenant's own
  answers and traffic reach the guest. An account of the other tenant, its
  roster, vCard, inbox, archive and uploads are not reached: a stanza for
  one is answered `remote-server-not-found`, as for a domain with no route.
  A domain of another tenant of the process is never offered to S2S, whether
  S2S is enabled or not.
- **Advertisement.** The home server lists `urn:waddle:s2s:0` in its
  `disco#info` to the accounts of every tenant when S2S client federation is
  supported, or when the process hosts more than one tenant. Clients then offer
  "Join a room on another server" and list remote rooms and Spaces.
- **Space notifications.** A guest that subscribed to a Space is sent its
  event notifications (rooms listed or retracted, configuration changes) from
  the Spaces service JID, to its bound resources on this process, without the
  publisher's address. They are decided as for a subscriber at another server:
  the subscription must be the guest's own, the guest must still be able to
  read the Space, and a room the event names must be open to other servers and
  admit the guest. Accounts that did not subscribe receive nothing, and an
  unsubscribe ends delivery.
- **Leaving.** When the guest's connection ends, its cleanup removes it from
  every room of the process that seats it, the other tenant's included.

## Limits

- Every tenant hosts guests of every other tenant: the rooms and Spaces of a
  non-default tenant take guests of the default tenant and of each other
  non-default tenant as those of the default tenant do. The tenant is found
  from the address a request names (its MUC or Spaces domain), and that
  tenant's own account domain, grants, bans, membership, room settings and
  stores decide the guest as a remote principal. Nothing is read from the
  guest's tenant, and the host tenant's state reaches the guest only as it
  reaches a remote peer.
- `federation.peers` in a `WaddleTenant` is no longer read to decide who can
  reach whom. The server still refuses a malformed entry, and the operator
  still projects the field; it has no other effect.
- A single replica, or clustering off, as on waddle-next. A room another
  replica holds is not reached through this path.
- A guest's display name reaches the room only once room presence carries
  server-stamped XEP-0172 nicknames. The reduced presence of a remote occupant
  drops a client's `<nick/>`.

## Enabling it for `rawkode.chat` and `waddle.social`

Nothing needs configuring: tenants of one process reach each other as soon as
the process hosts them. An owner of each room that should accept guests turns
its "Federated" setting on (room settings, or a `muc#owner` form submitting
`{urn:waddle:roomconfig}federated=1`), and the owner of each Space that
should be listed does the same for the Space.

No DNS record, certificate or S2S setting is needed for this. The
prerequisites below are needed only to federate with servers *outside* this
process.

## Managing a co-hosted tenant from a client

A tenant's `admins` may name an account of another tenant of the process,
such as `david@rawkode.academy` for `rawkode.chat`. A guest never creates a
room, so that administrator is how a room of the other tenant comes to
exist. The admin client (Android, Apple, Linux, and web through wasm) does
it with the ordinary admin commands, addressed to the other tenant:

- **Finding the tenants.** The home server's `disco#info` (the administrator's
  own server JID) carries `waddle#administered_tenants`, a `list-multi` field
  of the extended-info form `urn:waddle:server-info:0` (XEP-0128): the server
  domains of the other tenants of the process whose configured `admins` name
  the authenticated account. It is advertised to that session only, on its
  own server's answer: an account that administers no other tenant, or that
  asks about another tenant's server, sees no such field. Clients read it
  with `administeredTenants()` (FFI) or `administered_tenants()` (wasm).
- **Addressing a tenant.** `isCommunityOwner`, `adminUsersList` and every
  `admin*` method of the FFI take an optional `tenantDomain` (a bare domain,
  default the account's own server), and the wasm methods read an optional
  `tenant_domain` from their `args` object (a trailing parameter of
  `admin_users_list` and `is_community_owner`). It becomes the `to` of the
  XEP-0050 command, which the server decides from the session's
  authenticated JID: a non-administrator of that tenant is refused
  `forbidden`.
- **Creating a channel or Space.** `urn:waddle:admin:channels:create:0` and
  `urn:waddle:admin:spaces:create:0` take an optional boolean `federated`.
  Without it a channel gets the deployment's setting for new rooms and a
  Space starts closed to other servers.
- **Turning it on or off.** `urn:waddle:admin:channels:update:0` and
  `urn:waddle:admin:spaces:update:0` take `federated` as well; leaving it out
  keeps the setting. It does what the owner's form does: turning a room's
  setting off removes every occupant from other servers (status 333), and
  turning a Space's off forgets the subscriptions of accounts at other
  servers. Rooms of an enrolled host-grant scope and rooms the tenant's
  configuration declares are refused, as for every admin command.
- **Reading it back.** The list entries and the result of create and update
  carry `federated`.

For example, to open a channel of `rawkode.chat` to guests of `waddle.social`
from an Android session of `david@rawkode.academy`: read
`administeredTenants()`, then `adminChannelsCreate(args)` with
`tenantDomain = "rawkode.chat"` and `federated = true`. Turn it off later with
`adminChannelsUpdate` and `federated = false`.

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
  each other's S2S peers. That is why tenants of one process reach each other
  through the path above.

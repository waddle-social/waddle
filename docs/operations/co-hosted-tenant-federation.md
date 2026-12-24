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
- **Spaces service.** Discovery, listing Spaces and their rooms, and the
  other reviewed operations are decided for the guest as for a remote
  principal. A public Space is open to the guest; a private Space only to a
  guest that holds an affiliation in it, and is otherwise `item-not-found`.
  A Space lists the guest only its public rooms.
- **Which rooms.** There is no opt-in for other tenants or servers. The MUC
  service lists the guest its public rooms (`muc#roomconfig_publicroom`).
  A hidden room is not listed but is joined by its address. A group
  conversation answers `item-not-found`, like a room that does not exist.
  A guest never creates a room.
- **The room's rules apply.** Bans and members-only are enforced, and member
  affiliations granted to the guest's bare JID are honoured. Owner, admin and
  moderator standing in a room is honoured only when the owning tenant trusts
  the guest's home: see [Guests as hosts](#guests-as-hosts-of-a-room). It is
  never honoured in a Space.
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

## Guests as hosts of a room

A tenant can let accounts of another tenant of the process own, administer or
moderate its rooms, and host their calls (ADR-0020 D8, #3349).

1. List the guest's home, its account domain, in the owning tenant's manifest:

   ```yaml
   spec:
     federation:
       trustedHomes: [rawkode.chat]
   ```

   This gives nobody a standing. It allows one to be given.
2. An owner of the room, or an administrator of the tenant, grants the
   standing as to any other account: an affiliation or the moderator role in
   the room, or the affiliation with the admin console.

Without step 1 the grant is refused, and the refusal names the setting. A
standing the guest has at home, a role in another room, or a hat, gives
nothing here.

**The grant is for that tenant, not for its domain.** The server records the
lineage of the home's own database with an owner or admin affiliation. If the
home is deleted and another tenant is created under the same domain, its
accounts inherit nothing: a guest is then refused with "Your standing was
granted before your server changed. Ask an owner to grant it again." If the
same tenant returns with its own data, its grants count again.

- A home that does not have a database of its own has no lineage, and its
  accounts can be members but not owners or admins.
- After a restore of a home's database, enrol it with `adopt=`. The file keeps
  its lineage, but an account name that was freed and reused since the backup
  would otherwise keep the grants of its earlier holder. Guests from that home
  must then be granted their standing again.

**Taking it back.** Remove the affiliation, or take the home off
`trustedHomes`. The guest's authority ends with its next request. Within
moments a guest whose standing no longer counts is removed from the room and
from its call, and is told why. Its affiliation stays in the room's list
without counting, so it cannot enter until the home is listed again or an
owner removes the affiliation. When the home itself is removed from the
process, all its accounts leave the rooms.

**What stays with the tenant's own accounts.**

- The last owner of a room who is an account of the tenant itself cannot be
  removed. Guests do not count.
- Owning a room or a Space does not make a guest an administrator of the
  tenant. Only the manifest's `admins` do.

**What a guest host cannot do yet:** pin a message, mention everyone, invite,
write private messages in the room, or change its avatar.

An owner or admin affiliation of a guest from before this feature was never
bound to a home and never counted. The server deletes such affiliations when
it starts, and when the tenants it hosts or their `admins` change. That also
covers an account of another tenant that is taken off `admins`: it is a guest
from then on, and an affiliation it was given as an administrator is deleted.

## Limits

- Every tenant hosts guests of every other tenant: the rooms and Spaces of a
  non-default tenant take guests of the default tenant and of each other
  non-default tenant as those of the default tenant do. The tenant is found
  from the address a request names (its MUC or Spaces domain), and that
  tenant's own account domain, grants, bans, membership, room settings and
  stores decide the guest as a remote principal. Nothing is read from the
  guest's tenant, and the host tenant's state reaches the guest only as it
  reaches a remote peer.
- A `WaddleTenant` has no `federation.peers` field: who can reach whom is not
  configured. A manifest that still carries the key loads, and the server
  ignores it.
- A single replica, or clustering off, as on waddle-next. A room another
  replica holds is not reached through this path.
- A guest's display name reaches the room only once room presence carries
  server-stamped XEP-0172 nicknames. The reduced presence of a remote occupant
  drops a client's `<nick/>`.

## Enabling it for `rawkode.chat` and `waddle.social`

Nothing needs configuring: tenants of one process reach each other's public
rooms and Spaces under the standard XEP-0045 and XEP-0060 rules as soon as the
process hosts them. An owner keeps guests out of a room
by making it members-only, and keeps a room out of listings by making it
hidden (which does not stop a join by address).

No DNS record, certificate or S2S setting is needed for this. The
prerequisites below are needed only to federate with servers *outside* this
process.

## Managing a co-hosted tenant from a client

A tenant's `admins` may name an account of another tenant of the process,
such as `rawkode@rawkode.academy` for `rawkode.chat`. A guest never creates a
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
- **Creating and editing channels and Spaces.** With `tenantDomain` set, the
  create and update commands (`urn:waddle:admin:channels:create:0`,
  `urn:waddle:admin:channels:update:0` and the Spaces equivalents) run in that
  tenant's runtime, as they do for its own administrators: name, topic,
  `is_public` (XEP-0045 `muc#roomconfig_publicroom`) and `members_only`
  (`muc#roomconfig_membersonly`) of a channel, name, description and icon of a
  Space. Rooms of an enrolled host-grant scope and rooms the tenant's
  configuration declares are refused, as for every admin command.

For example, from an Android session of `rawkode@rawkode.academy`: read
`administeredTenants()`, then `adminChannelsCreate(args)` with
`tenantDomain = "rawkode.chat"` to create a channel in `rawkode.chat`, and
`adminChannelsUpdate` with the same `tenantDomain` to change it.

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

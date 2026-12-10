# Rooms from other servers in a Space

Status: proposal, revised after an independent architecture review. The
Space deletion fix it depended on merged in #3581.

## Goal

A Space admin can list a room that lives on another server in one of their
Spaces, the way Slack Connect or Discord channel following let a community
show a channel it does not host. Members see it in the Space beside its own
rooms, marked with its host, and join it themselves.

## What exists today

- **Wire.** A Space item is an XEP-0402 `<conference/>` bookmark whose item
  id is the room's bare JID (XEP-0503 "Discovering the content of a space").
  XEP-0503 does not describe a Space whose children sit on several services,
  "but it does not forbid it". ADR-0020 D4 restates that and adds nothing.
- **Server, publish** (`handlers/iq/spaces_publish.rs`). An item must name a
  managed room on this tenant's MUC service; anything else is answered with
  a bare `bad-request` (`PubSubError::InvalidJid`, `builders.rs`). The
  payload is stored as given. A publish is a *placement*: it writes the channel-space
  link, makes the Space the channel's `parent` (so Space admins gain the
  channel's `manage`, `moderate`, `delete`), moves the channel out of every
  other Space, and needs authority over the channel
  (`channel_placement_allowed`).
- **Server, retract** (`spaces_retract.rs`). Same domain rule; removes the
  link and the parent grant.
- **Server, remote readers** (`s2s_spaces.rs`, `bookmarked_room`). A reader
  at another server is told of an item only if it names a room of a MUC
  service of this process that the room's own rule would describe to it.
  Any other item is withheld.
- **Server, Space deletion** (`admin/spaces.rs`). Walks every item id, parses
  it as a `BareJid`, and for any whose localpart looks like a managed id
  calls `delete_channel_parent_tuple(room_jid, channel_id, node)` without
  checking the domain. Only `destroy_space_channel` checks
  `room_jid.domain() == muc_domain` ("Legacy space bookmarks may point at
  other MUC services"). Fixed in #3581, see §4.
- **Server, enrolled Spaces.** A publish to a Space an enrolled host-grant
  scope manages goes to `protected_space_bookmarks::write`
  (`pubsub_dispatch.rs`), not `handle_spaces_publish`.
- **Server, co-hosted tenants.** `bookmarked_room` (`s2s_spaces.rs`) and the
  co-hosted audience treat a room on *any* MUC service of this process as a
  room to describe, judged by that room's own rule. A Space item naming
  another tenant's room is therefore not withheld the way a room elsewhere
  is.
- **Server, admin list.** `spaces:list` counts every item as a channel
  (`counts_for_space`).
- **Autojoin.** Placements are seeded `autojoin` for default channels
  (`topology.rs`), and the client honours it for home rooms. XEP-0503's own
  example uses `autojoin='true'`. The client already drops it for rooms
  elsewhere.
- **Client** (`chat/src/lib/xmpp/discovery.ts`). A home Space item whose room
  is not of this deployment becomes a `remoteRoomSuggestion`: never joined on
  the Space's word. The sidebar shows it inside the Space once the user has
  joined the room themselves (#3577).

## Decision proposed

### 1. A Space item for a room elsewhere is a *link*, not a placement

A **link** is a Space item naming a room that is not on the Space's own
tenant's MUC service. A link:

- writes no channel-space link, no `parent` relationship, and grants nothing
  in the room;
- moves nothing: the same room may be linked from several Spaces, and from
  Spaces of other servers;
- is published and retracted on the Space's authority alone
  (`spaces_node_mutation_allowed`: the Space's owner or admin, or the
  deployment's right to change Spaces). This holds for a remote principal
  whose privilege is honoured (`spaces_remote.rs`), as for a session.

A **placement** is unchanged: an item naming a room on the Space's own MUC
service keeps today's rules.

A room on another tenant co-hosted in this process is **not** a link: it is
refused (§2). Every path that tells others of a Space's rooms treats such a
room as one of this process's own, so allowing it would need its own design.

An **enrolled Space** (one a host-grant scope manages) takes no links. Its
rooms change with its canonical topology only.

### 2. What the server accepts as a link

A publish naming a room off this tenant's MUC service is checked in this
order. Each refusal has one condition, and the tests assert it.

| Check | Refusal |
| --- | --- |
| The item id is a canonical bare JID with a localpart (`CanonicalBareJid::parse_exact`), and the payload is a valid XEP-0402 `<conference/>` for it | `bad-request` + `invalid-payload` (XEP-0060 "Bad Payload") |
| The Space is not enrolled in a host-grant scope | `not-acceptable` |
| Its domain is none this process serves, for any tenant: accounts, MUC, Spaces, upload, extensions | `not-acceptable` |
| This server federates, and admission does not deny the domain (`federation.admission().decide`, a local check) | `not-acceptable` |
| The Space holds fewer than the link cap (100) | `not-acceptable` |

The server does not contact the room's host on publish: that would put a
federation round trip and its failure modes on an admin action, and the
member's client checks the room when they look it up or join.

**What is stored.** The server stores a rebuilt `<conference/>` carrying
only `name`, cut to the room-name length limit. `autojoin`, `<password/>`,
`<nick/>` and `<extensions/>` are dropped: a link must not hand every
member a password, and it never joins anyone. Dropping `autojoin` instead
of refusing it lets clients that copy a user bookmark into a Space still
work.

**The cap.** Space nodes have no item limit (`max_items` is `u32::MAX` and
owner-configurable), and every item read, fan-out and deletion walks every
item. A fixed server cap on links per Space bounds that. The check runs
before the publish and may overshoot by a concurrent publish or two; that
is accepted.

### 3. Who sees a link

- **Local members** read and are notified of it like any Space item.
- **Remote readers** are not told of it (unchanged `bookmarked_room`, which
  returns nothing for a room on no MUC service of this process): the room
  rule that decides what a remote reader learns (ADR-0020 D10) is the
  host's to apply, and this server cannot apply it. A remote reader's own
  server can still learn the room from its host.
- **Admins** see links counted apart from channels in `spaces:list`;
  `counts_for_space` counts only rooms of this tenant's MUC service.

### 4. Item walkers (fixed in #3581)

Space deletion and purge turned every item with a localpart into a local
channel without checking its domain (`parse_managed_room_jid` accepts any
localpart). Channel relations are found by the room's MUC domain, so:

- **Single tenant:** a room elsewhere resolved to the default store. Walked
  first, it took a local channel's `parent` grant of the same name, and
  `spaces:delete` then left that channel alive.
- **Multi-tenant, room elsewhere:** no store; deletion and purge failed for
  good.
- **Multi-tenant, co-hosted tenant B's room:** where B has a Space of the
  same node name that is the room's parent, the grant was deleted in B's
  store, B's link could be cleared, and `spaces:delete` sent B's live room a
  `DestroyRoom` through the shared registry while leaving its catalog row.

#3581 makes `cascade_delete` and `unlink_space_rooms` take only items on the
Space's own tenant's MUC service as rooms. Every item is still retracted,
notified and purged. Rooms elsewhere also no longer reach
`refuse_host_grant_room`, so a linked enrolled room cannot block a deletion.

Before links ship, the remaining paths change too:

- `spaces_retract.rs` branches to a link retract instead of refusing;
- `counts_for_space` counts only own rooms (§3).

These were checked and need no change: `list_node_names_for_item` callers
(they key on local channel JIDs, which no link id equals), the
`spaces_items` backfill (reads channel-space links only), stale-bookmark
cleanup (placements only), and local fan-out.

### 5. Client

- **Add.** In a Space's menu, for those who can manage it: "Add a room from
  another server". The dialog takes an address, looks it up with the
  existing remote lookup (`useRemoteCommunities().lookUp`), shows its name,
  host and description, and publishes the link. Errors use
  `describeRemoteFailure`. The dialog is not offered while this server does
  not federate.
- **Show.** A link appears in its Space for every member, with the link icon
  and host domain (#3577). Not joined: a muted row whose click opens the
  room's lookup with a Join button. Joined: today's linked row. Once the
  room has been looked up, its own `disco#info` name replaces the name the
  Space gave it, so a Space cannot pass a room off as something else.
- **Remove.** The Space's admins get "Remove from Space" on a link; it
  retracts the item and leaves members' own bookmarks alone.
- Unread, mentions and the rail's unreachable mark count a linked room under
  its host's tile, as now.

### 6. ADR-0020 change

D4 gains: "A Space may list a room on another service as a link: a XEP-0402
item that places nothing, grants nothing, is changed on the Space's
authority alone, is withheld from readers at other servers, and may not
name a room of any service this deployment runs. A member joins it as any
room, decided by its host." The conformance audit row for XEP-0503 notes
links. No feature is advertised or removed.

## Tests

- `xep0503_spaces_ws.rs`:
  - a link is accepted with no parent tuple, no channel-space link and no
    move, and is stored as a bare `<conference name/>` (autojoin, password,
    nick and extensions dropped);
  - one room linked from two Spaces stays in both; a link is retracted;
  - refusals, each with its condition: a JID without localpart
    (`invalid-payload`); a local account, another tenant's room, an
    enrolled Space, a denied domain, federation off, the 101st link (each
    `not-acceptable`); a member without Space authority (`forbidden`).
- Space deletion (#3581): a room elsewhere named like a local channel does
  not spare it; deleting a tenant's Space that names a co-hosted tenant's
  room of the same node name leaves that room's grant alone.
- `spaces:list` counts links apart from channels.
- S2S: a remote reader of a Space with a link is not told of it.
- Chat: dialog flows, link rows joined and not joined, the room's own name
  replacing the Space's, removal.

## Decided in review

1. **Remote readers are not told of links.** The host decides what others
   learn (ADR-0020 D10); a reader's own server can learn the room from it.
2. **A co-hosted tenant's room is refused**, not treated as a link (§1).
3. **Links per Space are capped** at 100 (§2).

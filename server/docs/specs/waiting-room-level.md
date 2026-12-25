# Waiting-room level

Who waits for a moderator before entering a room's call (#3336).

Status: The server stores, shows, and raises the level. The waiting-room gate
applies it to room-call admission, preparing and active Muji presence, and SFU
join reports for unadmitted participants. Admission lasts for the call binding
and remains subject to removal and locking.

| Level | Who waits |
| --- | --- |
| `off` | Guests |
| `outsiders` (default) | Guests, and visitors from other tenants without a lasting role in the room |
| `everyone` | Everyone except the room's moderators |

## The room's level

The level is on the room's catalog row (`channels.waiting_room_level`, tenant
schema v19) and nowhere else. The room actor does not hold it, because an
actor's copy can lag another replica's change and a save would then undo it.

- **Owner form.** `{urn:waddle:roomconfig}waitingroom`, a `list-single` in the
  XEP-0045 §10.2 configuration form, named in Clark notation (XEP-0068 §3.4).
  - A form that leaves the field out leaves the level as it is.
  - An unknown, empty or repeated value is `<not-acceptable/>` (XEP-0045
    §10.1.3), and nothing in the form is applied.
  - The field is offered only where the level can be stored and the change
    recorded for the room's owners to read:
    - the room's address names a channel,
    - the owner's account belongs to a tenant of this deployment, and
    - the room's tenant has its own database. The default tenant's is the
      deployment's.

    Submitting the field elsewhere is `<not-acceptable/>`.
  - A change sends status 104 to the occupants (§10.2.1). The notice is part
    of the room's own update, like that of any other setting, and is withdrawn if
    the level cannot be saved.
- **Public information.** The same field name, as `text-single`, in the
  `urn:waddle:room:0` form of the room's disco#info when the room has a catalog row.

## Raising it for one call

The XEP-0050 command `urn:waddle:call:waiting-room:0` runs on the bare room
JID, for a live moderator of a live room call whose level is below `everyone`.

1. `execute` returns a form with the levels above the one in force (`level`)
   and a hidden `call`, which names this call.
2. `complete` submits both fields. So does `execute`, or no action at all, in the
   session of that form (XEP-0050 §3.4). `cancel` ends the session.

| Submission | Answer |
| --- | --- |
| A higher level | Completed; recorded |
| The level in force, `everyone` included | Completed; nothing recorded |
| A lower level | `<not-acceptable/>` |
| The call has ended or been replaced, or its room is not on record | `<item-not-found/>` |
| No longer a moderator | `<forbidden/>` |
| `call` or `level` missing, repeated or malformed | `<bad-request/>` with `<bad-payload/>` |
| Other fields as well | Ignored, as XEP-0004 requires |

Two moderators can have the form open at once. When one has raised the call to
`everyone`, the command is no longer offered, but the other's submission is still
answered by this table, and `cancel` still works. That holds only in a session the
requester opened. With an unknown session id, or somebody else's, the answer is
that of a command which is not offered, `<item-not-found/>`.

The raise is on the call's binding (`call_sfu_bindings.waiting_room_raise`), so
it ends with the call. Nothing takes a raise back.

## Reading it

The level in force is the higher of the room's level and the call's raise.

- `CallBindingStore::waiting_room` reads it in a caller's transaction, so an
  admission decision and the level it rests on are from one moment.
- `CallBindingManager::waiting_room` reads it outside one.

| Answer | When | What the gate (#1561) does |
| --- | --- | --- |
| `Level` | The room has a catalog row | Applies the level |
| `RoomNotOnRecord` | The room has none | Lets the room's moderators in and refuses everyone else |
| `NotARoomCall` | A 1:1 call | Nothing |

A level that cannot be read is an error, never a lower level.

Two kinds of room call have no catalog row:

- The creator called from a room they have not configured yet. The room is
  locked (XEP-0045 §10.1.1), so nobody else can enter it. The row is written when
  they submit the configuration form, or accept an instant room.
- The room was destroyed while its call was still ending.

Group conversations and rooms made by an administrator's command have a row from
the start.

### To settle in #1561

- **A room without a row has no public level.** Its disco#info omits the field.
  Where the owner form offers the field, it starts at `outsiders`. The gate
  admits only room moderators until the row exists.
- **Count such rooms before the gate ships.** A room made before rooms were locked
  on creation may be in use without a `channels` row, and the gate would then turn
  away everyone but its moderators. Count the persisted rooms in production that
  have none, and give them a row first.

## Audit

Both records are of kind `call` in the tenant's audit trail and commit with the
change they describe. Each names the actor, `from` and `to`.

| Event | Names |
| --- | --- |
| `room_waiting_level_changed` | The room; no call |
| `host_raise_waiting_room` | The room, the call, its binding and SFU |

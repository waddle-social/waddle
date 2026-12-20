# Waiting-room level

Who waits for a moderator before entering a room's call (#3336). This server
stores, shows and raises the level. Nothing holds anyone yet: the gate that
applies it is #1561.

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
    recorded: the room has a catalog row to keep it on, and the owner's account
    belongs to a tenant of this deployment. Submitting it elsewhere is
    `<not-acceptable/>`.
  - A change sends status 104 to the occupants (§10.2.1).
- **Public information.** The same field name, as `text-single`, in the
  `urn:waddle:room:0` form of the room's disco#info.

## Raising it for one call

The XEP-0050 command `urn:waddle:call:waiting-room:0` runs on the bare room
JID, for a live moderator of a live room call whose level is below `everyone`.

1. `execute` returns a form with the levels above the one in force (`level`)
   and a hidden `call`, which names this call.
2. `complete` submits both fields.

| Submission | Answer |
| --- | --- |
| A higher level | Completed; recorded |
| The level in force | Completed; nothing recorded |
| A lower level | `<not-acceptable/>` |
| The call has ended or been replaced, or is at `everyone` already | `<item-not-found/>` |
| No longer a moderator | `<forbidden/>` |
| A field missing, repeated or unknown | `<bad-request/>` with `<bad-payload/>` |

The raise is on the call's binding (`call_sfu_bindings.waiting_room_raise`), so
it ends with the call. Nothing takes a raise back.

## Reading it

The level in force is the higher of the room's level and the call's raise.

- `CallBindingStore::waiting_room` reads it in a caller's transaction, so an
  admission decision and the level it rests on are from one moment.
- `CallBindingManager::waiting_room` reads it outside one.

A 1:1 call answers `NotARoomCall`. A room without a catalog row has the default
level. A level that cannot be read is an error, never a lower level.

## Audit

Both records are of kind `call` in the tenant's audit trail and commit with the
change they describe. Each names the actor, `from` and `to`.

| Event | Names |
| --- | --- |
| `room_waiting_level_changed` | The room; no call |
| `host_raise_waiting_room` | The room, the call, its binding and SFU |

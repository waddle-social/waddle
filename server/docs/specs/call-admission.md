# Call admission: the waiting room

How a person held by a room's waiting-room level (#3336) asks to be let into
the room's call, and how a moderator answers (#1561). The levels and where they
are stored are in [waiting-room-level.md](waiting-room-level.md).

Status: design. Nothing here is built yet.

## Who is held

The gate runs wherever a token for a room call is admitted. It applies the level
in force, which it reads in the admission transaction.

| Who | `off` | `outsiders` | `everyone` |
| --- | --- | --- | --- |
| Moderator of the room, by a standing that counts | in | in | in |
| Account on the room's own tenant | in | in | held |
| Visitor with a lasting role (member, admin, owner) that counts | in | in | held |
| Visitor without one | in | held | held |

Guests do not exist yet (#1574). They are held at every level (#1578).

- **Let in once, let in for this call.** An account that was issued a token for
  this call (a row in `call_audit_admissions`) is not held again: a reload, a
  second device or a raise of the level does not send it back to the waiting
  room. Removal and lock still apply, and both take precedence.
- **A held person starts no call.** With no live call there is nobody to ask, so
  the request is refused and nothing is started.
- **A room without a catalog row** (`RoomNotOnRecord`) admits its moderators and
  refuses everybody else, without a waiting list.
- **1:1 calls** have no waiting room.
- The person must still be an occupant of the room when it joins the call.
  Being admitted replaces no other check.

## Knock

Namespace `urn:waddle:call-admission:0`, IQ `set` to the bare room JID. The
sender need not be an occupant, and a knock does not make it one.

```xml
<iq type="set" to="team@muc.example.org" id="k1">
  <knock xmlns="urn:waddle:call-admission:0"/>
</iq>
<iq type="result" from="team@muc.example.org" id="k1">
  <knock xmlns="urn:waddle:call-admission:0" status="waiting"
         expires="2026-12-24T18:05:00Z"/>
</iq>
```

`status` is `waiting` or `admitted`. `admitted` answers somebody who is not held.
`<withdraw xmlns="urn:waddle:call-admission:0"/>` takes a knock back.

| Situation | Answer |
| --- | --- |
| Could not enter the room (banned, members-only, void standing, visitors off) | The error a join would get; no moderator is told |
| No live call | `<item-not-found/>` |
| The call is locked, or a moderator removed the account from it | `<forbidden/>` with the text a join gets |
| Already waiting | `waiting` with the same `expires`; nobody is told again |
| Too many knocks | `<policy-violation/>`, type `wait` |

A Jingle `session-initiate` of a held person is refused with `<forbidden/>` and
the application condition `<knock-required xmlns="urn:waddle:call-admission:0"/>`.
A client that does not know the condition shows the text.

A room of a tenant that serves calls advertises `urn:waddle:call-admission:0` in
its disco#info.

## Answering

Two XEP-0050 commands on the bare room JID, offered to a live moderator while
somebody waits: `urn:waddle:call:admit:0` and `urn:waddle:call:deny:0`. `execute`
returns a form whose `person` field lists who waits; `complete` submits one.
The options are the waiting list. They are built as those of the remove command
are: bound to the call and to the occupant id, never an account address.

The first answer wins. The second moderator gets `<item-not-found/>`.

## Who is told

Personal notices (`urn:waddle:call-notice:0`), sent from the room's bare JID.

| Code | To | When |
| --- | --- | --- |
| `knock-waiting` | Moderators in the call; if there are none, moderators in the room | Somebody starts to wait |
| `admission-granted` | The device that knocked | A moderator admitted it |
| `admission-denied` | The device that knocked | A moderator denied it |
| `admission-unanswered` | The device that knocked | The knock timed out |

A moderator who enters the room while somebody waits is told as well. The body of
`admission-unanswered` says that nobody was available.

## Limits

- A knock waits for 5 minutes.
- An account has one waiting knock per call, whatever its devices, and may knock
  3 times in one call. A denied account may use what is left of its 3.
- 50 people may wait for one call.
- Every knock is charged to the rate limiter that room-call requests use, before
  it costs a read.

## State

`call_knocks`, in the owning tenant's database (tenant schema v21), one row per
call and account: the device that knocked, `waiting`, `admitted`, `denied`,
`expired` or `withdrawn`, the count of knocks and the expiry. It is a table of its
own because `call_admission` holds one decision per account, and an unlock deletes
its `admitted` rows.

It survives a restart, is shared by every replica, and is deleted when the call
ends. The expiry is read with the row, so a late timer admits nobody; a pass of
the call maintenance sends what is owed.

The gate is part of the admission transaction that lock and removal are read in.
A caller says what the account is (moderator, own tenant, lasting role or none)
as one typed value, and admission of a room call cannot be asked for without it.
That covers the first join, the exact rejoin, the final publication and the check
of a held token. A participant the SFU reports without having been let in is
ejected, as for a lock.

## Audit

Kind `call`, in the owning tenant's trail, committed with the change:
`knock`, `knock_admitted` and `knock_denied` (naming the moderator),
`knock_expired` and `knock_withdrawn`.

## Before the gate ships

- The web screens to knock (#1563) and to admit (#1562) exist. Until then a
  visitor without a lasting role would have no way in.
- Rooms in use in production without a `channels` row are counted and given one.
- disco#info stops showing a level for a room without a row.

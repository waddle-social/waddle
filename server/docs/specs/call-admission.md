# Call admission: the waiting room

How a person held by a room's waiting-room level (#3336) asks to be let into
the room's call, and how a moderator answers (#1561). The levels and where they
are stored are in [waiting-room-level.md](waiting-room-level.md).

Status: The server slices are implemented. The gate applies to room-call starts,
joins, rejoins, token publication, Muji markers, and SFU join reports. Bound
accounts can knock, withdraw, and read their wait with durable limits and expiry.
Moderators can admit or deny a wait. The server sends personal notices, times
out waits, and resumes delivery after a restart. The web client has the controls
to knock and to answer (see [Web client](#web-client)); native clients do not yet.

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

- **Let in once, let in for this call.** An account that passed the gate in an
  admission that was committed is not held again in that call: a reload, a second
  device or a raise of the level does not send it back to the waiting room.
  Removal and lock still apply, and both take precedence.
- **A held person starts no call.** With no live call there is nobody to ask, so
  the request is refused and nothing is started. The same goes for the call
  marker: a preparing or active `<muji/>` in the presence of a held person is
  refused, unless that device is in the call. The presence error is the one the
  Jingle request would get, `<knock-required/>` included, because XEP-0272 sends
  the marker first. Clearing the marker is always accepted.
- **Where the standing comes from.** The affiliation the room stores for the
  account, as `room_standing` counts it, for occupants and knockers alike. It is
  read for the request, just before the admission transaction. An account whose
  role is taken away in between is let in, as if it had joined a moment earlier.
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
`<withdraw xmlns="urn:waddle:call-admission:0"/>` takes a knock back, from any
device of the account. The answer is an empty result, also when nothing was open.

An IQ `get` with `<knock/>` reads the state without knocking: `waiting`,
`admitted`, `denied`, `expired`, or `none`. A client that reconnected uses it.
Somebody who is not held reads `admitted`, whatever the row says. A read changes
nothing. After a withdrawal it answers `none`.

Knocking again while waiting, from the same or another device, moves the wait to
that device: the answer goes there. The expiry stays.

For a knock, the first row that applies decides:

| Situation | Answer |
| --- | --- |
| Too many requests | `<policy-violation/>`, type `wait` |
| Could not enter the room (banned, members-only, void standing, visitors off) | The error a join would get; no moderator is told |
| No live call, or a room without a catalog row | `<item-not-found/>` |
| The call is locked, or a moderator removed the account from it | `<forbidden/>` with the text a join gets |
| Not held: by the level now in force, by its standing, or because it was let in earlier in this call | `admitted`. An open wait is closed as withdrawn |
| Already waiting | `waiting` with the same `expires`; nobody is told again |
| Denied 3 times in this call | `<not-allowed/>` |
| Started to wait 3 times in the last 15 minutes of this call | `<policy-violation/>`, type `wait` |
| 50 people already wait | `<resource-constraint/>`, type `wait` |

The rate limit is charged before anything is read. Whether the account may enter
is decided next, so that somebody who may not learns nothing about the call.

A withdrawal and a read share the first three rows: the rate limit, whether the
account may enter, and no live call. Lock and removal do not stop them, and they
do not touch an open wait: somebody who waited when the call was locked still
waits, and may take the knock back.

A Jingle `session-initiate` of a held person is refused with `<forbidden/>`. While
the call is live it carries the application condition
`<knock-required xmlns="urn:waddle:call-admission:0"/>`; with no live call it does
not. A client that does not know the condition shows the text.

A room of a tenant that serves calls advertises `urn:waddle:call-admission:0` in
its disco#info, to visitors only while the tenant lets them into its calls.

## Visitors

A knock, a withdrawal and a read by an account of another tenant of this process
go to the room's tenant, beside the host commands
(`visitor_host_commands::answer`), stamped with the bound address and charged to
the visitor before they cost the owner a read. While that tenant keeps visitors
out of its calls, each is answered with the `<forbidden/>` a visitor's call request
gets. `admit` and `deny` join the commands a visiting moderator may run. The
visitor's own tenant is not asked. A stream from another server reaches none of
this.

A deployment is one process (`server/charts/waddle-server/README.md`), so nothing
here is relayed between replicas. If the process does not hold the room, a knock,
a withdrawal and a read are answered `<service-unavailable/>`, type `wait`. That
is so after a restart until somebody enters the room: only the loaded room knows
its bans, so nothing is decided without it. The client tries again.

## Answering

Two XEP-0050 commands on the bare room JID, offered to a live moderator while
somebody waits: `urn:waddle:call:admit:0` and `urn:waddle:call:deny:0`. `execute`
returns a form whose `person` field lists who waits; `complete` submits one.
The options are the waiting list. Each value is bound to the call and to the
occupant id, as in the remove command. Its label is the account's bare JID: the
person may hold no nickname in the room, a name it chose itself proves nothing,
and XEP-0045 shows real JIDs to moderators.

The first answer wins. The second moderator gets `<item-not-found/>`. While the
call is locked, `admit` is refused with a text that says so, and people keep
waiting. `deny` still works. `admit` checks room entry and visitor policy again.
If the person can no longer enter, it returns `<item-not-found/>` and the wait
stays open. If that person is still ineligible at timeout, the wait ends as
unanswered.

## Who is told

Personal notices (`urn:waddle:call-notice:0`), sent from the room's bare JID.

| Code | To | When |
| --- | --- | --- |
| `knock-waiting` | Moderators in the call; if there are none, moderators in the room | Somebody starts to wait. Value `account` |
| `knock-closed` | The same, and moderators who heard of the wait | A wait ended. Values `account` and `outcome` |
| `admission-waiting` | The device that waits | It starts to wait |
| `admission-granted` | The device that waits | A moderator admitted it |
| `admission-denied` | The device that waits | A moderator denied it |
| `admission-unanswered` | The device that waits | The knock timed out |
| `admission-call-ended` | The device that waits | The call ended |

These moderators are looked up for as long as the person waits. If the last
moderator leaves the call, those in the room are told. A moderator who joins the
call or enters the room while somebody waits is told as well. Nobody is told twice.
Somebody the room refuses meanwhile, by a ban for example, is sent nothing more.
If the room cannot be read, as after a restart, the notice is sent. The body of
`admission-unanswered` says that nobody was available. If the person is no longer
held when the knock times out, because the level or its role changed, it gets
`admission-granted` instead. That is not an admission: if the level is raised
before the person joins, the person has to knock again. In a locked call, or
after a removal, it gets `admission-unanswered` whatever the level is. The same
two notices, `admission-granted` and `knock-closed`, are owed when the account
passes the gate from another device while it waits.

An owed notice is tried until it is delivered or 5 minutes have passed.

## Limits

- A knock waits for 5 minutes.
- An account has one waiting knock per call, whatever its devices. After 3
  denials in one call it may not knock again in it.
- An account may start to wait 3 times in 15 minutes, however the earlier waits
  ended, so that knocking and withdrawing cannot flood the moderators. Nobody is
  locked out for the rest of the call by waits that went unanswered.
- 50 people may wait for one call.
- Every knock is charged to the rate limiter that room-call requests use, before
  it costs a read.

## State

`call_waiting_room`, in the owning tenant's database (tenant schema v21), one row
per call and account, compared exactly: the device that waits, `waiting`,
`admitted`, `denied`, `expired` or `withdrawn`, the count of denials, the starts
of its last waits, the expiry, and the notices still owed. An account that passes
the gate without knocking gets an `admitted` row in the transaction that commits
its admission. It is a table of its own because `call_admission` holds one
decision per account, and an unlock deletes its `admitted` rows.

The row survives a restart. Reads and answers check the wait deadline.
A loop beside call maintenance expires waits and sends owed notices. A room
that is unavailable at timeout supplies no standing, so the wait expires as
unanswered.

When the call ends, everybody who still waits is owed `admission-call-ended`.
So is a device whose `admission-granted` was not delivered yet. Other personal
answers stay owed to their original devices. Those rows go
when the notice is accepted or five minutes have passed since the transition.
A new call has its own rows.

The gate is part of the admission transaction that lock and removal are read in.
A caller says what the account is (moderator, own tenant, lasting role or none)
as one typed value, and admission of a room call cannot be asked for without it.
That covers the first join, the exact rejoin and the final publication. A new call
is checked in the transaction that starts it. A participant the SFU reports
without having been let in is ejected, as for a lock.

## Audit

Kind `call`, in the owning tenant's trail, committed with the change:
`knock`, `knock_admitted` and `knock_denied` (naming the moderator),
`knock_expired` and `knock_withdrawn`. A wait that ends with its call is told by
the end of the call.

## Web client

- **Knocking (#1563).** A join refused with `<knock-required/>`, by the marker's
  presence error or by the Jingle request, knocks by itself. The marker's refusal
  carries that condition in place of `<update-rejected/>`, and clients read it as a
  refused update, never as a refused room join.
- `admission-granted` starts an ordinary join, without moving the person to the
  room. During another call, or long after the wait ran
  out, the client offers the join instead.
- After a reconnect or a reload the client reads its knock. If it still waits, it
  knocks again, which moves the wait to the new connection. If the room refuses
  that, as while the call is locked, the wait goes on and the client looks again
  every 30 seconds. It also reads the knock when the wait should have run out and
  no notice came.
- **Answering (#1562).** The list is built from `knock-waiting` and `knock-closed`,
  and is shown only while the room gives the device the role `moderator`. It is
  hidden while nobody is in the call, and emptied on a new session, after which the
  rooms tell it again.
  An answer runs the command and picks the option whose label is the account.

## Before the gate ships

- Count rooms in use in production without a `channels` row and give them one.

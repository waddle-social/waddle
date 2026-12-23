# Scheduled meetings: an event's dedicated room (#1571)

A meeting is a community calendar event that has a room of its own. There is
no meeting object: the event is the xCal item it always was
(`urn:xmpp:calendar:0` on the community service, see
[event planning](event-planning.md)), the room is a MUC room at the tenant's
MUC service, and the server keeps the two in step. Everything here is in the
private namespace `urn:waddle:meeting:0`, which the community service and
every dedicated room advertise in disco#info.

## Wire shape

```xml
<vevent xmlns='urn:ietf:params:xml:ns:xcal'>
  <uid>evt-1</uid>
  …
  <workspace xmlns='urn:waddle:event-planning:0'
             room='event-5b0c….@muc.example.com'/>
  <dedicated-room xmlns='urn:waddle:meeting:0'/>
</vevent>
```

- `<dedicated-room/>` on an event's master `<vevent/>` asks for a room of its
  own. A client sends it alone; the server adds `<workspace room=…/>`.
- The server names the room: `event-<uuid>` at the tenant's MUC service. A
  `<workspace/>` the client sends on a marked event is discarded. Once an
  event has a live dedicated room, every later publish of the item is stamped
  with that room and the marker, whatever the client sent, so an edit cannot
  detach or re-point the room.
- An event without the marker may name a room (`<workspace room=…/>`) only at
  the tenant's own MUC service. A room on any other domain is refused with
  `<not-acceptable/>`.
- A `<vevent/>` that changes a single occurrence (one with a
  `<recurrence-id/>`) has no room of its own: on every calendar event, marked
  or not, the server drops a `<workspace/>` or `<dedicated-room/>` sent on
  one, and each occurrence resolves to the master's room.
- A calendar event the service cannot read is not stored: the publish is
  refused with `<bad-request/>` and the XEP-0060 condition
  `<invalid-payload/>`. That is a `<vcalendar/>` without a master
  `<vevent/>` (only changed occurrences), with dates that contradict each
  other, with a `<recurrence-id/>` that is no date, with a `<workspace/>`
  whose `room` is no address, or with more than one `<workspace/>` or
  `<dedicated-room/>` on a `<vevent/>`. So every rule here is applied to what
  the service read, and nothing it did not read is stored on a `<vevent/>`
  under these names. Reply items are validated on their own.
- A member's publish over an event that is someone else's is refused with
  `<forbidden/>` before any of these rules is applied to what it carries.
- An organiser whose events already have 50 open dedicated rooms in the
  tenant is refused another with `wait` `<resource-constraint/>`. See
  [limits](#limits).
- A reply item (`<uid>-rsvp-<localpart>`) is never an event: it holds exactly
  one `<vevent/>` and gets no room, whatever it carries. Neither does an item
  without a publisher, which has no organiser to own one.

Subscribers of the calendar are notified once per publish, with the item as
stored (room and marker included). A cancelled event is announced with an
XEP-0060 `<retract/>` notification.

## The room

A dedicated room is a managed channel of type `meeting` in the tenant's
channel catalog. It is members-only and hidden, and no owner form changes
either. It does not count towards the tenant's `maxRooms`.

- The **organiser** (the item's publisher) is its owner.
- The event's **attendees** that are accounts of the tenant become members.
  Membership is additive: a publish grants the attendees the event did not
  list before it, and never removes anyone, so a member the owner removed is
  not put back by the next edit.
- **Attendees of a co-hosted tenant**, one the same server process runs,
  become members by the same rule. See
  [Attendees of another tenant](#attendees-of-another-tenant).
- Attendees on any other domain get nothing (guests: #1574).
- The **community's owners** are admitted as owners when they join, without a
  permission tuple. This outranks any affiliation the room records for them.
- Owners and members that are accounts of the tenant get an XEP-0402 bookmark
  for the room.

Provisioning writes the channel row, the permission tuples and the bookmarks.
The room itself is opened like any dormant managed channel, by the first
join. Until then a member reads its disco#info, answered from the catalog;
anyone a join would refuse gets `<item-not-found/>`.

Provisioning runs after the item is stored and is idempotent: the item is
read, the event's live room is found or created (a partial unique index
allows one live room per event), the organiser is made owner if they hold no
standing in the room, members and the archive due time are brought in line,
and the room is stamped into the stored item with a compare-and-write on the
item as read. If the item changed meanwhile it is read again; if it is gone,
the cancel rule runs.

The stamp is the mark of a finished provisioning. If the organiser's or an
attendee's membership cannot be written, the publish still succeeds and the
event is stored, but it is left (or put back) without `<workspace room=…/>`,
and the sweep finishes it: until an event is stamped with its room, every
attendee it lists is invited, not only those a publish added. A bookmark that
could not be published is the exception: the membership is on record, so the
retry leaves it at that and the account finds the room through the event.

That covers a write that fails, not a process that dies. See
[limits](#limits) for an edit whose room step never ran.

**Whose room.** A live room under an item id is the event's only if the item
was stored before the publish and its publisher is the room's organiser. A
publish of a new item, or of one with another organiser, that finds a live
room under its id has found what an earlier event left behind (a cancel whose
room step has not run): the cancel rule is applied to that room first, and
the new event gets a fresh room. If the old room cannot be settled the
publish is refused with `<internal-server-error/>`. A cancel settles the room
before the retraction is announced.

No form re-types or opens a dedicated room. The admin console's
`channels:update` refuses a change of type to or from `meeting` with
`<not-allowed/>`; it and the owner's XEP-0045 configuration form may rename
the room and set its topic, while members-only, hidden and no password are
forced whatever they submit. An update that names the type the room
already has (`meeting`, as a form round-trip does) is not a change. The
configuration form records no owner in a dedicated room: a community owner
who submits it holds the room as before, for as long as they own the
community.

A dedicated room is removed only by cancelling its event. An owner's XEP-0045
`<destroy/>` and the admin console's channel delete are refused with
`<not-allowed/>` and a text saying to cancel the event.

The room's planning workspace (`urn:waddle:event-planning:0`) is stored under
the room's own identity rather than the room actor's incarnation, so it
survives the room going dormant and a restart.

## Attendees of another tenant

An attendee whose address is at the account domain of another tenant of the
same server process is a member of the room like any other, never an owner or
a moderator. The room stays members-only and hidden: being invited is what
opens it. An account of that tenant that was not invited is refused, and reads
`<item-not-found/>` from the room's disco#info, as a local non-member does.

The address's domain decides, against the tenants the server runs now. The
other tenant's accounts are never looked up (ADR-0021), so an address without
an account gets a membership nobody can use, and nobody is told that the
account does not exist.

**The switch.** The event's own tenant decides with
`calls.visitorsEnabled`. While it is off, a publish that adds such an attendee
to an event that has or asks for a dedicated room is refused and nothing is
stored:

```xml
<iq type='error' …>
  <error type='modify'>
    <not-acceptable xmlns='urn:ietf:params:xml:ns:xmpp-stanzas'/>
    <visitors-disabled xmlns='urn:waddle:meeting:0'/>
  </error>
</iq>
```

- The switch holds for hand-written affiliations too. In a dedicated room, a
  room owner's `muc#admin` set that raises such an account to member or above
  gets the same error. Keeping, lowering or removing a standing, and banning,
  always work. The admin console's commands refuse every account of another
  tenant, switch on or off.
- Added means not listed by the stored event while that event already had the
  marker. Any edit that adds no such attendee succeeds.
- Turning the switch off removes nobody who was invited before, and neither
  does taking them off the event. They stay members until an owner removes
  them. Cancelling the event does so only when the room was never used: a
  used room keeps its members, who can join and write until it is archived,
  and join and read after that (see [Lifecycle](#lifecycle)).
- An attendee already listed who is not a member when the switch is off (the
  provisioning had not finished, or their tenant was not co-hosted when they
  were listed) is not admitted, and the event counts as provisioned. Turning
  the switch on later does not admit them either: take them off the event,
  save it, then add them again and save.
- Settings that cannot be read count as off.

**The number.** An event lists at most 32 such attendees. A publish that adds
one and leaves more than 32 listed is refused in the same way, with
`<too-many-visitors xmlns='urn:waddle:meeting:0'/>`; an edit that adds none
succeeds however many are listed. Attendees of the tenant, and those on
servers this process does not run, are not counted. This bounds who is listed
at one time, not who is let in over time: taking attendees off an event does
not end their membership, so an organiser who swaps them for others, edit
after edit, can have more than 32 admitted. Nothing limits that number. Only
the invitations sent to them are limited (see [Limits](#limits)).

**What clients offer.** A server lists the feature
`urn:waddle:meeting:0#visitors` in its own disco#info, to its own tenant's
accounts, while it hosts another tenant and the switch is on. A client offers
to invite someone by address only then. The feature does not say which other
tenants there are. An attendee on a server this process does not run can
always be listed on an event, for information; they get no access.

**What the room sends them before they join.** Nothing but the invitation
below. A member of the room's own tenant has an inbox row for the room, and
hears of new messages and gets mobile notifications without having joined. A
co-hosted member has none of that, joined or not: the room's tenant writes to
no other tenant's inbox, clients or devices. In the room they get its
messages and its history as any occupant does.

**How they learn of the room.** They cannot read the calendar, which serves
its own tenant's accounts, and their bookmarks are in their own tenant's PEP
service, which this one neither writes to nor reads. A bookmark they make
themself is theirs, and outlives the room. When they are made a member, the
room sends them the mediated invitation of XEP-0045 §7.8.2, from the room's
bare JID and on behalf of the organiser, without a reason or the event's
title. It is account traffic of the receiving tenant: a blocked room or
organiser, and a nonexistent account, get it dropped silently; an account
that is offline finds it at its next session.

The invitation travels on the in-process route between tenants, which runs
only with the server's S2S support (`WADDLE_S2S_ENABLED`). Without it they are
a member and can join, but somebody has to give them the room's address. It is
sent once and is best effort, as a bookmark is: one that could not be sent is
not sent again.

**The call.** A seated visitor joins the room's call as a member does, while
the owner's tenant lets visitors in ([Visitors](call-sfu-binding.md#visitors)).
It cannot be a host of the call yet (#3349).

## Lifecycle

| Row column                | Meaning                                              |
| ------------------------- | ---------------------------------------------------- |
| `meeting_event_id`        | The calendar item id of the room's event.            |
| `meeting_organizer_jid`   | The organiser, for the per-organiser limit.          |
| `meeting_archive_due_ms`  | When the sweep archives the room. `NULL`: never.     |
| `meeting_cancelled_at_ms` | Set when the event was cancelled and the room kept.  |
| `archived_at_ms`          | Set when the room was archived.                      |

**Archive due time.** 30 days after the end of the event's last occurrence.
A series without an end has none. Every publish recomputes it while the room
is neither cancelled nor archived.

**Cancel rule.** When the event is retracted:

- a room that was never used is removed: its row, the room, its permission
  tuples and its own accounts' bookmarks, its planning workspace;
- a used room is kept and marked cancelled, and is due to be archived 30 days
  after the event's last occurrence that had ended by then, or 30 days after
  the cancellation when none had.

The check and the removal or the mark are one write, so a first message or
call cannot fall between them. A room is used once its archive holds a message an occupant sent, or a call
took place in it. A call that was started and that nobody connected to is not
use: the call's anchor, which the room itself writes to its archive when the
call is started, is not a person's message, and a call binding that ended
`cancelled` (its token window expired with nobody seen at the SFU) is not a
call that took place. A call is counted from the first participant the SFU
saw, and while its binding is still open: the stored data does not tell a
call one person sat in alone from one that was answered.

A cancelled room no longer belongs to an event: the same item id, published
again, is a new event and gets a new room.

**Archived.** An archived room is closed to new activity and stays readable.
Refused, with `cancel` `<not-allowed/>` and the application condition
`<archived xmlns='urn:waddle:meeting:0'/>`:

- a groupchat message of any kind (pins, reactions and corrections included);
- a Muji `session-initiate`: nobody starts or joins a call;
- a planning publish or retract.

Joining, the archive (XEP-0313), the planning workspace and disco#info keep
working. The room's Waddle metadata form in disco#info carries
`{urn:waddle:roomconfig}archived` (`0` or `1`) for dedicated rooms. The flag
is on the channel row, so it survives a restart, and no form sets it. The
call gate, the planning workspace and disco#info read the row, so they close
as soon as any node archives the room; groupchat messages are refused by the
loaded room, which on another node learns of it in that node's next sweep.
A loaded room that was told stays archived: no configuration change re-opens
it.

## The sweep

A janitor runs every 10 minutes (`WADDLE_MEETING_ROOM_SWEEP_INTERVAL`,
seconds). Per tenant it:

1. archives the rooms that are due, except one with a call in progress, which
   a later pass archives;
2. tells the locally loaded actors of rooms archived in the last 48 hours
   that they are archived (another node may have archived them);
3. applies the cancel rule to a live room whose event has been missing from
   the calendar for more than five minutes: a cancellation that was stored
   but whose room step never ran;
4. finishes the provisioning of a marked event that is not stamped with its
   live room (it has none, or the room step stopped or failed before it
   finished): room, owner, the full attendee list as members, then the stamp.
   An event that is stamped is taken to be finished, whatever an edit since
   then added.
   An account with a recorded affiliation, an outcast included, is never
   re-invited. Subscribers are notified of the stamped item.

Archiving is a conditional update, so of several nodes sweeping at once one
archives a room.

## Limits

- 50 open dedicated rooms per organiser per tenant, counted in the
  transaction that creates the room, on the publish path and in the sweep.
  Open means neither cancelled nor archived. A used room whose event was
  cancelled therefore leaves the count at once, although it exists until it
  is archived and its retention runs out; so does an archived room of an
  event that is still on the calendar.
- A marked event stored while its organiser is at the limit (two publishes
  racing) keeps the marker and has no room until one is free; the sweep
  retries.
- Dedicated rooms are outside the tenant's `maxRooms`.
- A room bookmark whose publish failed is not published again, and neither is
  an invitation that could not be sent.
- If the server stops between storing an edit and writing the membership of
  an attendee the edit added, and the event was already stamped with its
  room, that attendee never becomes a member: the stamp says the event is
  finished, so the sweep passes it by. This holds for attendees of the tenant
  too. Take them off the event, save it, then add them again and save.
- 32 co-hosted attendees listed on an event at one time. Successive edits can
  admit more than that to its room, without a limit on how many.
- 64 invitations to co-hosted accounts per organiser in 24 hours, whatever
  the events and rooms. It bounds how many accounts an organiser can send
  something, not how many become members: past it an attendee still becomes a
  member, but is sent no invitation, then or later.
  The count is kept in memory: each replica has its own, and a restart clears
  it.
- An attendee who was listed before their tenant became co-hosted, or before
  the server admitted co-hosted attendees, is not admitted to a room that is
  already provisioned: take them off the event, save it, then add them again
  and save.
- No Waddle client shows a room's mediated invitation: not the web, Apple,
  Android or Linux app. Meeting links open for the event's own tenant alone.
  Whoever uses one of those apps is not notified, and needs the room's address
  from the organiser; the web app has "Copy room address" on the event.

## Audit

Records of kind `meeting` in the tenant's audit trail, naming the event by
item id and the room by address, never the event's text:

- `meeting_scheduled`, `meeting_edited`, `meeting_cancelled`: a publish of a
  new event, of an existing one, and a retract, with the account that did it.
  Every calendar event is recorded, with a room or without.
- `meeting_room_created`, `meeting_room_archived`, `meeting_room_removed`:
  appended in the transaction that changes the room's row.

## Recurring events

A repeating event is one item, so it has one room: every occurrence, a moved
one included, is held in the room the master `<vevent/>` names. A changed
occurrence (a `<vevent/>` with a `<recurrence-id/>`) names no room and asks
for none; the server drops a `<workspace/>` or `<dedicated-room/>` sent on
one.

The archive due time follows the series. It is 30 days after the end of the
last occurrence that is not cancelled, counting a moved occurrence where it
was moved to, and is recomputed by every publish: cancelling the last date or
shortening the series moves it back, extending the series moves it forward. A
series without an end, or one that runs more than five years ahead, has none.
A series with no occurrence at all (every date its rule names is cancelled)
is due 30 days after the publish that left it so, so its room does not stay
open, and count against the organiser's limit, for ever.
When the event is cancelled part-way through, the cancel rule counts from the
last occurrence that had ended.

**Cancelling the last remaining occurrence is cancelling the event.** A
publish is refused when it

- cancels an occurrence the stored event did not (the master gains an
  `<exdate/>`), and
- leaves the event without an occurrence that ends after now.

```xml
<iq type='error' …>
  <error type='modify'>
    <not-acceptable xmlns='urn:ietf:params:xml:ns:xmpp-stanzas'/>
    <last-occurrence xmlns='urn:waddle:meeting:0'/>
  </error>
</iq>
```

Nothing is stored. The client cancels the event instead, by retracting the
item, and the cancel rule above applies to its room. The rule holds for every
event on the calendar, with a room or without, and for everyone who may change
the event: its organiser and the community's owners. Someone who may not
change it gets `forbidden`, as for any other change.

It is about cancelling dates and nothing else:

- a publish that adds no `<exdate/>` is not refused, so an event whose dates
  have all passed can still be edited;
- an event without a recurrence rule has no occurrences to cancel one by one
  and is left alone: an `<exdate/>` on it means nothing, to this rule or to
  the archive due time;
- a series that still has occurrences more than five years ahead is taken to
  go on;
- a new item is stored as sent.

### Limits of recurring events

- **How far a rule is walked.** Occurrences are found by walking the rule
  from its start. A walk stops after looking at 100,000 calendar days (a
  daily rule 270 years long), wherever the start lies and whatever `COUNT`
  says; a week costs 7 days, a month 31, a year 366, or 1 when the rule
  picks a single day of it. A rule that is cut short is taken to go on: its
  room has no archive due time and none of its dates is "the last". Cancelled
  and changed dates are looked up, not searched, so their number does not
  add to the cost of a walk.
- **Dates.** A calendar date has a four-digit year (`0000` to `9999`). Any
  other year is not read, and the property is treated as absent: an event
  with such a `DTSTART`, `DTEND`, `UNTIL` or `EXDATE` is stored and read
  without it. A `<recurrence-id/>` is the exception. One that is not read
  for its year is a `<recurrence-id/>` that is no date, so the event is
  unreadable and the publish is refused with `<invalid-payload/>`.
- **Unsupported `FREQ`.** A rule with a frequency other than `DAILY`,
  `WEEKLY`, `MONTHLY` or `YEARLY` is not read as a rule. The event is
  treated as one that does not repeat: its archive due time counts from its
  first occurrence, and the last-occurrence rule leaves it alone.
- **`RDATE`** is not modelled. Dates added to a series that way are not
  occurrences here.

## Not in this slice

Guest invitations and their per-occurrence windows (#1574), and call hosts from
a co-hosted tenant (#3349).

Tests: `crates/waddle-server/tests/it/proto_calendar_meeting_ws.rs`,
`crates/waddle-server/tests/it/proto_calendar_cohosted_meeting_ws.rs`,
`crates/waddle-server/tests/it/proto_calendar_cohosted_invitation_ws.rs`,
`crates/waddle-server/tests/it/proto_calendar_recurring_meeting_ws.rs`.

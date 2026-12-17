# Event planning workspaces

Event planning data is private to the persistent members of an event's MUC room.
The public community xCal calendar and its ICS feed are a separate projection:
private event metadata, travel details and planning objects must never be published
to that calendar. The existing room conversation supplies replies, attachments,
mentions and per-room notification controls.

## Who may change a community calendar event

The calendar is the XEP-0060 node `urn:xmpp:calendar:0` on the community
service; an event is one xCal item, published and retracted there (#2932).

- **Create.** The node's publish model is open, so any account the node lets
  publish (every member; an outcast is refused) creates an event. The service
  records the creator as the item's publisher and writes it as the
  `<organizer/>` of every `<vevent/>`, replacing what the client sent.
- **Edit, or cancel one date.** Both are a republish of the item. The
  organiser and community owners may; anyone else gets `<forbidden/>`. The
  organiser check is made by the store in the transaction that writes the item.
  An owner's edit leaves the event with its organiser.
- **Cancel.** A retract, for the organiser, community owners, and the owners
  and admins of the room the event names (`<workspace room=…/>`, #3612). A
  room's owners and admins cancel only; they do not edit. Naming a room gives
  its owners and admins the right to cancel only that event, and only the
  organiser or a community owner sets it. An open room answers from its
  affiliation list. A managed channel's owners and admins also come from the
  permission store, as on a join, so they cancel while the room is not open:
  after a restart, or once it went dormant.
- **One item, one event.** Every `<uid/>` in a member's item must be the
  item id (a `<vevent/>` without one is read as the item id); otherwise the
  publish gets `<forbidden/>`. Clients store a new event under its own uid and
  keep a series' changed and cancelled dates in the same item, so whoever owns
  the item id owns the event. Without this, a member could publish another
  item carrying someone else's uid, or a changed date of their series, and it
  would be shown as theirs. Community owners are not held to it.
- **An owner's write is conditional.** It goes through only if the item is
  new or still the organiser's it was read with, so an owner's change made
  while the event was cancelled and created again by someone else is refused,
  not written over the new event.
- An event stored before organisers were recorded has no publisher, and only a
  community owner changes it.
- A community owner is an account the admin console admits: a configured
  administrator, or an account holding the Owner affiliation on any node of
  the tenant's Spaces service (#3613).
- **Which room.** An event names a room only at the tenant's own MUC
  service; any other is refused with `<not-acceptable/>`. An event that asks
  for a room of its own (`<dedicated-room xmlns='urn:waddle:meeting:0'/>`) is
  given one by the server, which then writes `<workspace room=…/>` itself:
  see [scheduled meetings](scheduled-meetings.md).
- Replies are separate items (`<uid>-rsvp-<localpart>`), each written by the
  attendee it names. Only that carve-out and community owners write an item
  with such an id, so an event cannot be stored where a reply would be read.

Clients decide only what to offer: New event to every member, Edit and Cancel
to the organiser (`<organizer/>` against their own bare JID, without case) and
to community owners (the admin-command probe they already use for the admin
console, which ends in the same check as this rule), and Cancel alone to an
owner or admin of the event's room, as the room's affiliation list names them.

## Transport and access

Use XEP-0060 IQs addressed to the event room's **bare JID**, with node
`urn:waddle:event-planning:0`. Only item retrieval, publication and retraction are
supported. Subscription, configuration and node-administration requests are denied;
clients refresh the workspace explicitly. Every request checks current MUC
membership, including for offline members. A nonmember occupant of an open room
cannot access planning objects. Revoking membership revokes subsequent reads and
writes without a separate PubSub affiliation synchronization step.

Objects persist independently through the existing PubSub storage. Internally,
the node is scoped to the room lifecycle, so destroying and recreating the same
room address cannot expose the previous event's planning data, including when a
request from the old lifecycle finishes late. An event's dedicated room
([scheduled meetings](scheduled-meetings.md)) is the exception: its address is
never reused and only cancelling its event removes it, so its node is scoped to
the room's own identity and outlives a restart. Once that room is archived its
workspace is read-only: a publish or retract gets `<not-allowed/>` with
`<archived xmlns='urn:waddle:meeting:0'/>`. The service
stamps both the payload author and PubSub publisher from the authenticated sender.
Organizer edits preserve the original authenticated publisher rather than
transferring authorship.
Members can replace or retract their own objects. Current task assignees can
manage their assigned tasks while preserving attribution and assignment. Owners
and administrators can moderate shared objects. The overview uses reserved ID `event` and is editable only
by owners and administrators. Travel records, votes and attendance remain authored
by the person publishing them.

No planning payload is broadcast through PubSub subscriptions: this avoids stale
subscriptions retaining access after a person leaves the event. The backing node
also uses whitelist access and disables last-item and payload notifications.

## Payload

`waddle_xmpp_core::event_planning::PlanningItem` is the shared typed contract. The
payload root is `<item xmlns='urn:waddle:event-planning:0' id='…' kind='…'>`.
The server adds `author='person@example.com'`.

Supported kinds are `event`, `link`, `task`, `itinerary`, `decision`, `travel`,
`expense`, `poll`, `vote`, and `attendance`. Ordinary IDs are at most 128 bytes and
cannot contain a colon. Each payload has a `title`; votes and attendance may use an
empty title. Optional scalar child elements are:

- `description`, `category`, `location`, `url`, `assignee`;
- `timezone` (IANA identifier), `starts-at` and `ends-at` (RFC 3339 instants);
- `completed` and `pinned` (literal `true` or `false`);
- `amount-minor` (non-negative integer for expenses), `currency` (uppercase ISO code);
- `subject` (referenced poll ID), `attendance`, and `status`.

Repeated `participant` children contain bare JIDs. Polls contain at least two
`<option id='stable-id'>Human-readable choice</option>` children; votes contain
`<selection>stable-id</selection>` children. Scalar fields cannot repeat.

An unscheduled event omits its timestamps. If an end is supplied, a start is
required and the end must be later. Timezone changes alter presentation, not the
stored instant. Links accept HTTP(S) URLs without embedded credentials. Expense
amounts use minor units to avoid floating-point rounding and stay within the
JavaScript safe-integer range so native-created expenses remain readable on web.

`status` is `proposed`, `confirmed`, or `cancelled`. `attendance` is `invited`,
`interested`, `going`, or `declined`. Attendance IDs are
`attendance:{authenticated-bare-jid}`. Vote IDs are
`vote:{poll-id}:{authenticated-bare-jid}`. A person cannot publish another person's
response. Poll choices are checked against the referenced poll; `completed=true`
closes a poll to voting.

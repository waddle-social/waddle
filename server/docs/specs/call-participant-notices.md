# Call participant notices (#3333)

Every call feature sends what a participant must know through
`waddle_server::call_notices::CallNotices`. The rule is
[decision 5 of #3278](https://github.com/waddle-social/waddle/issues/3278).
The owning tenant governs the call, including visitors.

## Delivery

- Room-wide notices go to the room's occupants as ordinary groupchat
  messages from the room's bare JID. Examples are recording started or
  stopped, captioning started, and an owner ending the call.
- Personal notices go to one exact participant resource, never to the room
  or the participant's other resources. Examples are being muted, removed
  or refused, waiting, and nobody being available. They use a normal message
  from the room's bare JID, as in XEP-0045's room-authored informational
  messages. They are not private chat from another occupant. The feature selects
  the device the notice concerns, including one that is waiting to join a call.
  The person's other devices stay quiet (decided 2026-12-11).
- Every message has a short, plain, readable body. A client that does not
  know the feature can still show it. The structured form carries the same
  meaning as a stable code and named plain-text values, for example:

  ```xml
  <message from="team@muc.example.org" to="ana@example.org/web" type="groupchat">
    <body xml:lang="en">Bea started recording this call.</body>
    <notice xmlns="urn:waddle:call-notice:0" code="recording-started">
      <value name="actor">Bea</value>
    </notice>
    <no-store xmlns="urn:xmpp:hints"/>
  </message>
  ```

  The example code is illustrative; each feature defines its own codes and
  named values. Clients must recognize the room's bare JID as the sender
  before trusting the structured form as a server notice. A message from
  an occupant's room/nick is not a server notice.
- Notices are not kept in the room's archive. All carry XEP-0334
  `no-store`; personal notices also carry `no-copy`.

### Calls ended by a tenant owner or deployment operator

`call-ended-by-owner` has the English body
`The tenant owner ended this call.`
`call-ended-by-operator` has the English body
`A deployment operator ended this call.`
Both codes follow the same delivery rules. The operator's UUID stays in
the owning tenant's audit trail.

- For a room call, the terminal Muji sweep sends a groupchat message from
  the room's bare JID to each current room occupant's full JID. It carries
  `no-store` and no named values. If a successor binding exists, the sweep
  skips the notice because the room has a new call.
- For a 1:1 call, the transaction recording the administrator's termination request
  saves the currently joined devices across teardown attempts. The server
  sends a normal message from the owning tenant's domain JID to each of those
  full JIDs. It carries `no-store` and `no-copy`.
  The values `initiator` and `sid` identify the initiator's bare JID and
  the Jingle session ID so the client can associate the notice with that call.

The room notice element is
`<notice xmlns="urn:waddle:call-notice:0" code="call-ended-by-owner"/>`.
When both signaling devices are known, direct administrative ends use
XEP-0166 `session-terminate` with `success` and the readable explanation.
This changes the earlier tenant-owner reason from `expired`. XEP-0166
reserves `expired` for exceeding a predefined time limit. SFU drain
signaling is unchanged.
Both paths select the readable body using the owning tenant's call language.
Delivery is best effort after terminal state commits. A room broadcast error
logs a warning and increments `waddle.call.owner_end.room_notice.failed`
for an owner or `waddle.call.operator_end.room_notice.failed` for an operator.
The sweep can finish after this error, so a failed broadcast cannot delay
the next call.

## Muted by a moderator

The personal notice code is `muted-by-moderator`. Its `actor` value is the
moderator's room nickname. The English body is “{actor} muted your audio.”
Send it once to each call device whose audio publication the SFU accepted
for mute. This includes devices of co-hosted visitors. A device receives
the notice only after at least one of its publications is muted.

## Waiting for admission

`knock-waiting` has the `account` value, the bare JID of the person waiting.
The English body is “{account} is waiting to join the call.”
`knock-closed` has the same `account` value and an `outcome` of `admitted`,
`denied`, `expired`, or `withdrawn`. Its English body is “{account} is no
longer waiting to join the call.” Send these notices to moderators in the call,
or to moderators in the room if none are in the call. A moderator entering the
room also receives `knock-waiting` for each current wait, oldest first.

The waiter receives a personal notice on the device recorded for the wait.
These notices carry no named values.

| Code | English body |
| --- | --- |
| `admission-waiting` | You are waiting for a moderator to let you in. |
| `admission-granted` | You can join the call now. |
| `admission-denied` | A moderator did not let you into the call. |
| `admission-unanswered` | Nobody was available to let you in. You can ask again. |
| `admission-call-ended` | The call has ended. |

## Language

The feature supplies English text and the translations it supports.
For now features ship English only; a translation is added when a tenant
asks for one (decided 2026-12-11). Waddle clients do not depend on the
body's language, since they render the structured form.
The component selects the owning tenant's call setting `default_language`
(manifest `calls.defaultLanguage`), not the recipient's home tenant or
client language. It looks for an exact tag first, then the first translation
with the same primary language subtag, then uses English. Tag comparisons
ignore case. A tenant set to `nb-NO` can use an `nb` translation, and a tenant
set to `nb` can use an `nb-NO` translation. The body's `xml:lang` identifies
the selected translation's tag or `en` for the English fallback.

Waddle clients render the structured code and values in the user's own
language. If a client does not recognize the code, it still shows the body.
The same tenant language setting is the default caption language.

## Consent and join

Recording and captioning are consent-bearing. They apply to room calls,
not 1:1 calls. A feature activates the current notice using the exact
call binding ID, rather than sending it as a one-off broadcast. A change
replaces the notice with the same code. When the state stops, the feature
deactivates that code and sends its stopped notice if required.

Active notices are state, not message history. They live in the owning
tenant's database with their translations, scoped to the immutable call
binding. They survive a server restart and are visible to every replica.
Ending a binding deletes them; a successor in the same room cannot inherit them.

The production Muji join path reads all active notices under the same
tenant writer transaction as token admission. It prepares the joiner's
personal notice stanzas before minting the token, then places them before
the token-bearing session-accept on the same ordered response. No token is
exposed to the joiner before those notices. A state read failure aborts
admission. The server does not wait for a client acknowledgment.

Features must record consent state before enabling the feature. They must
serialize start, stop, their corresponding broadcasts, and call termination
against the exact binding. The active state is durable; the live broadcast is
not a durable delivery queue and is not atomic with updating that state.
If the broadcast fails, activation is still recorded. A feature starting
after join admission must notify current occupants through the room-wide
path. Delivery does not prove that a human read or accepted a notice.

## Client minimum

Every client owes:

- Show the recording and captioning notice.
- Show a waiting state and allow leaving it.
- Show why the user was muted, removed or refused.
- Ring for an incoming call even when the user's own tenant has no call service.
- Never show a control the server did not offer.

The server never depends on a client to enforce anything. All policy,
authorization and media enforcement stays on the server.

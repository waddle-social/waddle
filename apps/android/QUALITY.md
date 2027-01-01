# Android quality matrix

Feature parity with the web client is no longer the bar; a feature counts
when it keeps working under network churn and does not regress visually.
Each row says what guards it today. Update the row in the same PR that
changes the feature.

| Column | Meaning |
| --- | --- |
| Web | Parity with `chat/`: ✅ full, 🟡 partial, ❌ missing, 🚫 out of scope |
| Churn test | A JVM test drives the real `ConnectionLoop`/session against a fake transport through drops, handoffs, half-open sockets or released demand |
| Screenshot | Roborazzi golden in `app/src/test/screenshots` (light and dark), verified in CI |
| On device | Last verified by hand on hardware; `—` means not yet |

Definition of done for an Android PR: a Roborazzi diff for UI changes, a
churn test for session changes, and an on-device check before release.

## Connection and delivery

| Area | Web | Churn test | Screenshot | On device |
| --- | --- | --- | --- | --- |
| Reconnect forever with jittered backoff | ✅ | `ConnectionLivenessTest` | — | — |
| Liveness probes (foreground, handoff, send failure, every 180 s) | ✅ | `ConnectionLivenessTest` | — | — |
| Demand-gated connection (push mode releases the stream) | n/a | `ConnectionDemandTest` (core and app) | — | — |
| Never asks the server to hold a session (XEP-0198 resume off) | n/a | `ConnectionDemandTest` | — | — |
| Outbox replays first after reconnect, one pass per row | ✅ | `XmppSessionManagerCatchupTest` | — | — |
| Bounded parallel rejoin and MAM catch-up | ✅ | `XmppSessionManagerCatchupTest` | — | — |
| History ingested once (MAM pages only) | ✅ | `TimelinePublishTest` | — | — |
| Live rows and a later MAM catch-up interleave by time (an unstamped live row sorts at arrival, never before history already seen) | n/a | `TimelineStoreTest` | — | — |
| Push over UnifiedPush (XEP-0357, Web Push provider) | ✅ | `PushRegistrarTest`, `PushMessageHandlerTest` | `settings` | — |
| Push over FCM in the Play build (XEP-0357, FCM provider; RFC 8291 ciphertext only), one transport and one device at a time | n/a | `PushCoordinatorTest`, `FcmEnvelopeKeysTest`, `PushRegistrarTest`, `PushStateStoreTest` | — | — |
| Stay-connected foreground service (FOSS build; no distributor, or by choice) | n/a | — | `settings` | — |
| Inline reply and mark-read hold the stream until delivered | n/a | — | — | — |
| Own presence (ADR-010): available in the foreground or a live call; held in the background, away after 10 min and xa after 30 min with XEP-0319 idle, on a wake alarm that survives deep sleep; a manual status from another device overrides it; nothing for notification actions | 🟡 | `XmppSessionManagerPresenceTest`, `XmppSessionManagerStatusPreferenceTest`, `ConnectionDemandTest` (app) | — | — |
| A drop mid-pipeline ends the attempt at once; the next stream restarts the pipeline | n/a | `ConnectionLoopReadyWorkTest` | — | — |
| Push and the live stream (the XEP-0160 flush included) announce each message once, by XEP-0359 stanza-id | n/a | `AnnouncedItemsTest` | — | — |

Push mode limits, by design: incoming calls ring only while the app is
open (the server has no call push class), and DM pushes wait while any
other session of the account is online.

## Messaging

| Area | Web | Churn test | Screenshot | On device |
| --- | --- | --- | --- | --- |
| Channels, DMs, group DMs | ✅ | `XmppSessionManagerTest` | `timeline`, `dms`, `home` | — |
| Browse another server from Rooms → Browse rooms (domain → its Spaces and rooms with joinable state; loading, empty and error states): Add channel, Add space (follows it and joins the rooms its server hosts) or Add everything; Remove channel, Remove space or Remove server (confirmed). Followed Spaces persist per account in the session DataStore, are re-read on each ready stream, and the Space's room adds, removals and renames arrive live (no reload). The channel list (sidebar and Rooms) groups remote rooms under a server heading, a group per Space, then the server's other rooms. A room another server lists but does not host is shown, never bulk-joined | 🟡 | `XmppSessionManagerRemoteSpacesTest`, `RemoteSpacesStoreTest`, `ServerAddressTest`, `BrowseServerViewModelTest`, `RoomGroupingTest` | `browse_server`, `browse_server_failed`, `browse_server_empty`, `rooms_servers`, `sidebar_servers` | — |
| Rooms on other servers (`urn:waddle:s2s:0`): join by address or `xmpp:` join URI from Rooms, per account; the room's refusal is shown; kept as an autojoin XEP-0402 bookmark and listed with its server. No click-to-load gate for media from other servers yet (web has one) | 🟡 | `XmppSessionManagerRemoteRoomTest`, `RoomAddressTest`, `RemoteRoomsTest` | — | — |
| Room passwords (XEP-0045 §7.2.1): optional entry password when creating a room; owner settings show "Password protected" (never the secret) and set, change (empty keeps) or remove it, through `muc#owner` for home rooms and the admin channel commands for an administered tenant. Entering a protected room (prompt on `not-authorized`) is not done: the shared client's `join_room` has no password parameter yet | 🟡 | `XmppSessionManagerRoomAdminTest`, `RoomSettingsViewModelTest`, `HomeViewModelCreateChannelTest` | — | — |
| Grouped rows, day separators, unread divider, mentions | ✅ | `FeedEntriesTest` | `timeline` | — |
| Replies, threads, reactions, corrections, retraction | ✅ | `XmppSessionManagerVerbsTest` | `timeline`, `message_actions` | — |
| Attached reply card under thread roots (faces, count, age, latest reply); tapping a post with replies opens its thread | 🟡 | `ThreadActivityTest`, `ConversationTimeTest` | `conversation_mention_popover` | — |
| Message avatar or author name opens the author's profile, with "Message" to their DM (timeline and thread) | 🟡 | `MessageAuthorTest` | `conversation_author_profile` | — |
| Composer (formatting, mentions, slash commands, attachments); room `@` mentions also reach people with no MUC presence via XEP-0055 directory search | ✅ | `MessageComposerJvmTest`, `MentionTokenizerTest`, `ConversationViewModelTest`, `XmppSessionManagerMentionDirectoryTest` | `composer` | — |
| People shown by OIDC display name (XEP-0172 stamps, directory search, own vCard FN; fallback stamp → nick → localpart) on rows, replies, threads, typing, members, People, DMs, search, calls, notifications and own profile; `@` picker shows and filters by display name or handle and inserts `@Display Name` with an XEP-0372 `xmpp:<bare JID>` reference; received mentions read as the referenced account's name; 1:1 DMs offer the peer and directory users and send a mention directory; own room echoes recognised by real JID | 🟡 | `DisplayNamesTest`, `XmppSessionManagerDisplayNamesTest`, `MentionsTest`, `RichBodyTest`, `MentionSpanTrackerTest`, `MentionTokenizerTest`, `ComposerControllerTest`, `NotificationPolicyTest` | — | — |
| People on other servers: name read from their vCard4 over S2S when no stamp or search result names them (once per JID, 4 at a time, rate-bounded, 10 min negative cache, 1 h after a stanza error, never for the own domain, rooms or anonymous occupants); a globe marker after the name on rows, members, DMs and the profile sheet shows the full JID and home server on tap, long-press or hover | 🟡 | `RemoteNameResolverTest`, `RemoteUsersTest`, `MessageAuthorTest` | — | — |
| Paste, keyboard-insert or drop an image into the composer: sent at once as an encrypted XEP-0363 attachment (web stages it first) | 🟡 | — | — | — |
| Social layout (Settings → Timeline): newest at top under a top-pinned composer; grouping, day separators and the unread divider follow the flipped order | ✅ | `FeedEntriesTest` | `timeline_social` | — |
| Read markers and sync (0333, 0490) | ✅ | `XmppSessionManagerReadStateTest` | — | — |
| Search (MAM full text) | ✅ | — | — | — |
| Link previews, stickers, GIFs, encrypted files (0448) | ✅ | — | `timeline` | — |
| OMEMO | ❌ | — | — | — |

## Shell and surfaces

| Area | Web | Churn test | Screenshot | On device |
| --- | --- | --- | --- | --- |
| Tabs: Home, DMs, Activity, You | ✅ | — | `home`, `dms` | — |
| List-detail panes on tablets and foldables | n/a | `ListDetailNavigationTest` | — | — |
| Sign-in (device authorization) | ✅ | `SessionBootstrapTest` | `login` | — |
| Settings, profile, members | ✅ | — | `settings`, `members` | — |
| Theme follows the system by default; Night or Daylight pin it | n/a | `UserPrefsTest` | `settings` | — |
| Calls (1:1 and Muji) | ✅ | — | — | — |
| Relay credentials for a call, asked of the call's own mixer once it accepted us; a refusal ends the call with the mixer's explanation, any other failure connects without them | ✅ | `CallRelayServicesTest` | — | — |
| A call during an XMPP outage: kept while its media is connected, for six minutes without a stream at most; ended at once by a rejected sign-in or while still being set up, and when its media drops; a resource conflict counts as an ordinary lost connection, because the client reconnects after one and a late bind of its own earlier attempt can draw one on a healthy stream (departs from #3722, which ends the call, by the user's decision; the web still ends it); an unanswered ring is kept and answered on the next stream; a hang-up or a decline is sent, and a room call advertised again, on the next stream | 🟡 | `CallOutageTest` | — | — |
| Room call moderation, including lock and unlock, join refusal notices and viewer labels. A call that holds you in its waiting room says so; there is no way to ask to be let in yet. | 🟡 | `RoomHostControlsTest`, `CallStoreMucTest`, `LiveKitGrantTest` | — | — |
| Community: feed (0472), stories (0501) | ✅ | ❌ | — | — |
| Events: create/edit/delete, RSVP and private trip workspaces (links, tasks, itinerary, decisions, polls, travel, expenses, calendar export) | 🟡 | No churn coverage; `EventDatesTest`, `PlanningValidationTest` and `PlanningMoneyTest` cover 11 date/timezone, URL, export and currency cases | `sidebar`, `sidebar_large_text`, `home_tab` (entry only) | — |
| Meeting links (`https://waddle.chat/meet/<event id>`): the meeting's state as time passes, joining its call, opening its room | 🟡 | `MeetingViewModelTest` and `MeetingJoinTest` (a calendar that comes late or fails, and a reconnect); `XmppSessionManagerRemoteRoomTest` (a stream lost while the room has not answered); `MeetingTextTest`; link parsing, handover and the manifest filter in `MeetingLinkTest`, `MeetingLinkInboxTest`, `MeetingLinkFilterTest` | `meeting_*` (upcoming, live, refused, left room, in another call, without calls, ended, not found; live at 1.3× text) | — |

Event creation and planning compile in the Android app. The eleven JVM validation cases do not cover reconnects, room permissions, native rendering or an on-device planning flow; those remain separate verification work. The Events sidebar entry has six shell goldens: `sidebar`, `sidebar_large_text`, and `home_tab`, each in light and dark mode. These were rendered by hosted Linux x86 CI and visually reviewed. The Home dashboard goldens are unchanged from main.

Meeting links are partial: archived rooms are not recognised, and the calendar is read when the page opens and on reconnect, not live. The JVM tests stand in for the shared client's recurrence expansion, which they cannot load. The goldens were rendered by hosted Linux x86 CI and reviewed; loading, a failed calendar and an event without a room have none. The system handing over a link, the microphone prompt, the page itself and a joined call have not been seen on a device. Links open in the browser until waddle.chat serves an `assetlinks.json` (see the README).

Resume community surfaces only once the rows above are verified on device.

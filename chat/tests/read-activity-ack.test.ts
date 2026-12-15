import { expect, spyOn, test } from "bun:test";
import { effectScope, nextTick, ref } from "vue";
import { applyEntries, createInboxState, markReadInState } from "../src/services/inbox";
import * as notifications from "../src/shell/notifications";
import { useChatReadActivity } from "../src/shell/read-activity";

test("reading a room or thread closes only its banners, for this account", async () => {
  using close = spyOn(notifications, "closeNotificationsForReadConversations").mockResolvedValue(undefined);
  const room = "general@conference.example.com";
  const inboxState = ref(createInboxState());
  const dms = ref([{ peerJid: "carol@example.com", unreadCount: 2 }]);
  const scope = effectScope();
  scope.run(() => useChatReadActivity({
    appReady: ref(true),
    session: ref({ jid: "Alice@example.com/web" } as never),
    xmppClient: ref({} as never),
    activePage: ref("chat"),
    sidebarMode: ref("channels"),
    activeChannelId: ref(null),
    channels: ref([{ id: "general", name: "General", jid: room }]),
    channelUnread: { inboxState, channelUnreadMap: () => ({}), unreadForRoomJid: () => 0, hydrateFromInbox: async () => true } as never,
    dmConversations: { totalUnreadCount: ref(0), conversations: dms, activePeerJid: ref(null), hydrateFromInbox: async () => true } as never,
    messaging: { isPinnedAtEdge: ref(true), latestRemoteMessageId: ref(null), clearChannelActivity: () => undefined, reconcileRoomActivity: () => undefined, liveUnreadCounts: ref(new Map()), mentionedChannelCounts: ref({}) } as never,
    dmMessaging: { isPinnedAtEdge: ref(true), latestRemoteMessageId: ref(null) } as never,
    activeTarget: ref(null),
    roomJidForChannelId: () => room,
  }));

  const row = { kind: "muc" as const, partner: room, lastStanzaId: "s", lastUpdated: 1 };
  inboxState.value = applyEntries(inboxState.value, [{ ...row, unread: 2 }, { ...row, thread: "t1", unread: 1 }]);
  await nextTick();
  expect(close).not.toHaveBeenCalled();

  inboxState.value = markReadInState(inboxState.value, room);
  await nextTick();
  const isRead = close.mock.calls.at(-1)![0];
  expect(isRead({ to: "alice@example.com", conversation: room })).toBe(true);
  expect(isRead({ to: "bob@example.com", conversation: room })).toBe(false);
  expect(isRead({ to: "alice@example.com", conversation: room, thread: "t1" })).toBe(false);

  // A DM has one row: reading it closes its thread banners too.
  dms.value = [{ peerJid: "carol@example.com", unreadCount: 0 }];
  await nextTick();
  expect(close.mock.calls.at(-1)![0]({ to: "alice@example.com", conversation: "carol@example.com", thread: "t9" })).toBe(true);
  scope.stop();
});

import { describe, expect, test } from "bun:test";
import { effectScope, nextTick, ref } from "vue";
import type { ChannelSummary } from "../src/lib/chat-types";
import type { WaddleSession } from "../src/lib/server-auth";
import type { DmConversation, LiveDmMessage, LiveRoomMessage } from "../src/lib/xmpp-client";
import { applyEntries, createInboxState } from "../src/services/inbox";
import {
  selectUnreadDmCandidates,
  selectUnreadRoomCandidates,
  useUnreadOverview,
} from "../src/lib/unread-overview-state";

const session = { jid: "alice@waddle.example/web", username: "alice" } as WaddleSession;
const GROUP = "g1@muc.waddle.example";
const ROOM = "general@muc.waddle.example";
const channels: ChannelSummary[] = [
  { id: "general", name: "General", jid: ROOM },
  { id: "g1", name: "Bob, Carol", jid: GROUP, isGroupDm: true },
];
const muc = { kind: "muc" as const, lastStanzaId: "s" };

function dm(partial: Partial<DmConversation> & { peerJid: string }): DmConversation {
  return { peerUsername: partial.peerJid.split("@")[0]!, unreadCount: 0, ...partial };
}

function dmMessage(id: string, fromJid: string, createdAt: string): LiveDmMessage {
  return { id, peerJid: "bob@waddle.example", fromJid, nick: fromJid.split("@")[0]!, body: id, createdAt, createdAtSource: "archive", type: "message" };
}

async function settle() {
  for (let i = 0; i < 6; i += 1) {
    await nextTick();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

describe("unread direct messages in the Inbox", () => {
  test("group DMs are unread room candidates", () => {
    const state = applyEntries(createInboxState(), [{ ...muc, partner: GROUP, unread: 2, lastUpdated: 5 }]);
    expect(selectUnreadRoomCandidates(state, channels).map((c) => c.channel.id)).toEqual(["g1"]);
  });

  test("selects unread 1:1 conversations, newest first", () => {
    const picked = selectUnreadDmCandidates([
      dm({ peerJid: "old@x", unreadCount: 1, lastMessageAt: "2026-01-01T00:00:00Z" }),
      dm({ peerJid: "read@x", unreadCount: 0, lastMessageAt: "2026-01-03T00:00:00Z" }),
      dm({ peerJid: "new@x", unreadCount: 2, lastMessageAt: "2026-01-02T00:00:00Z" }),
    ]);
    expect(picked.map((c) => c.peerJid)).toEqual(["new@x", "old@x"]);
  });

  test("lists rooms, group DMs and DMs together by recency, with the DM's unread messages", async () => {
    const roomPage = async (_space: string, channelId: string) => ({
      messages: [{ id: `${channelId}-1`, roomJid: channelId === "g1" ? GROUP : ROOM, nick: "bob", body: "hi", createdAt: "2026-01-01T00:00:00Z", createdAtSource: "archive", type: "message" } as LiveRoomMessage],
      complete: true,
    });
    const personal: string[] = [];
    const client = {
      queryMamPage: roomPage,
      queryMamThreadPage: roomPage,
      queryPersonalMamPage: async (peerJid: string, _max: number, _page: unknown, scope?: string) => {
        personal.push(`${peerJid} ${scope}`);
        return {
          messages: [
            dmMessage("b1", "bob@waddle.example/x", "2026-01-02T00:00:00Z"),
            dmMessage("b2", "bob@waddle.example/x", "2026-01-02T00:01:00Z"),
            dmMessage("mine", "alice@waddle.example/web", "2026-01-02T00:02:00Z"),
            dmMessage("b3", "bob@waddle.example/x", "2026-01-02T00:03:00Z"),
          ],
          complete: true,
        };
      },
    };
    // Inbox stamps in seconds: the room is newest, the group DM oldest, the DM between.
    const state = applyEntries(createInboxState(), [
      { ...muc, partner: ROOM, unread: 1, lastUpdated: Date.parse("2026-01-03T00:00:00Z") / 1000 },
      { ...muc, partner: GROUP, unread: 1, lastUpdated: Date.parse("2026-01-01T00:00:00Z") / 1000 },
    ]);
    const dmConversations = ref([
      dm({ peerJid: "bob@waddle.example", peerUsername: "bob", unreadCount: 2, lastMessageAt: "2026-01-02T00:03:00Z" }),
      dm({ peerJid: "carol@waddle.example", unreadCount: 0 }),
    ]);
    const scope = effectScope();
    const overview = scope.run(() => useUnreadOverview({
      xmppClient: ref(client as never),
      session: ref(session),
      channels: ref(channels),
      inboxState: ref(state),
      dmConversations,
    }))!;
    await settle();

    expect(overview.groups.value.map((g) => [g.kind, g.roomJid])).toEqual([
      ["room", ROOM],
      ["dm", "bob@waddle.example"],
      ["group-dm", GROUP],
    ]);
    const card = overview.groups.value[1]!;
    expect([card.channelName, card.channelUnreadCount, card.threads.length]).toEqual(["bob", 2, 0]);
    expect(card.channelMessages.map((m) => m.id)).toEqual(["b2", "b3"]);
    expect(personal).toEqual(["bob@waddle.example account"]);

    // Marking it read (unread → 0) drops the card.
    dmConversations.value = dmConversations.value.map((c) => ({ ...c, unreadCount: 0 }));
    await settle();
    expect(overview.groups.value.map((g) => g.kind)).toEqual(["room", "group-dm"]);
    scope.stop();
  });
});

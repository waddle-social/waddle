// Tests for XEP-0313 §4.3.4 stale-cursor recovery in the MAM paging
// composables. These exercise the control-flow path that detects an
// `item-not-found` response on a `{type:"before"}` page request, drops the
// stale cursor, resets loading flags, and re-fetches the tail page — for
// both channel and DM sides.

import { describe, expect, mock, test } from "bun:test";
import { ref } from "vue";
import { IDBFactory } from "fake-indexeddb";
import { seedAccount, wireSession } from "./helpers/account-registry";
import { writeRoomPage } from "@/channels/recent-room-pages";
import { useChannelLiveMerge } from "../src/channels/live-merge";
import { ChannelPendingUpdates } from "../src/channels/pending-updates";
import { useChannelMamPaging } from "../src/channels/mam-paging";
import { useDmMamPaging } from "../src/dms/mam-paging";
import type { BrowserXmppClient, LiveDmMessage, LiveRoomMessage } from "../src/lib/xmpp-client";
import type { ChannelSummary } from "../src/lib/chat-types";
import type { WaddleSession } from "../src/lib/server-auth";
import type { TimelineMessage } from "../src/lib/chat-ui";

const session: WaddleSession = {
  username: "alice",
  jid: "alice@example.com/desktop",
  session_id: "tok",
  xmpp_websocket_url: "wss://example.com/ws",
};

const channel: ChannelSummary = { id: "space_room", name: "Room" };

function makeRoomMessage(id: string, body: string): LiveRoomMessage {
  return {
    id,
    type: "message",
    roomJid: "space_room@muc.example.com",
    fromJid: "alice@example.com/desktop",
    nick: "alice",
    body,
    timestamp: Date.now(),
    isSelf: false,
  } as unknown as LiveRoomMessage;
}

function makeDmMessage(id: string, body: string, peerJid: string): LiveDmMessage {
  return {
    id,
    type: "message",
    peerJid,
    fromJid: "alice@example.com/desktop",
    nick: "alice",
    body,
    timestamp: Date.now(),
    isSelf: false,
  } as unknown as LiveDmMessage;
}

describe("useChannelMamPaging — XEP-0313 §4.3.4 recovery", () => {
  test("automatic route hydration does not query a room that still requires access", async () => {
    const queryMamPage = mock(async () => ({
      messages: [],
      firstArchiveId: null,
      complete: true,
    }));
    const fetchRoomPins = mock(async () => []);
    const paging = useChannelMamPaging({
      session: ref(session),
      xmppClient: ref({
        queryMamPage,
        fetchRoomPins,
      } as unknown as BrowserXmppClient),
      activeSpaceId: ref("space"),
      activeChannelId: ref("space_room"),
      currentChannel: ref(channel),
      messages: ref<TimelineMessage[]>([]),
      firstUnseenId: ref<string | null>(null),
      timelineEl: ref(null),
      scrollDirection: ref("bottom"),
      pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""),
      clearActionError: () => {},
      normalizeError: (e) => String(e),
      pendingEchoClientIds: new Set<string>(),
      appendQueuedMessages: (timeline) => timeline,
      roomJidForChannel: () => "space_room@muc.example.com",
      isRoomAccessRequired: () => true,
      scrollToPinnedEdgeAndPin: async () => true,
      persistLastSeen: () => {},
    });

    await expect(
      paging.loadMessages("space", "space_room", 0, [], {
        intent: "automatic",
      }),
    ).resolves.toBe("loaded");

    expect(queryMamPage).not.toHaveBeenCalled();
    expect(fetchRoomPins).not.toHaveBeenCalled();
    expect(paging.isLoadingMessages.value).toBe(false);
    expect(paging.hasOlderMessages.value).toBe(false);
  });

  test("loadOlderMessages: item-not-found on a before-cursor triggers cursor reset + tail-page refetch", async () => {
    const tailMessages = [makeRoomMessage("m1", "older"), makeRoomMessage("m2", "newer")];

    const queryMamPage = mock(async (_space: string, _channel: string, _max: number, param: { type: string }) => {
      if (param.type === "before") {
        // First before-cursor query returns the §4.3.4 condition.
        throw new Error("stanza error: item-not-found");
      }
      return { messages: tailMessages, firstArchiveId: "arch-1", complete: false };
    });

    const xmppClient = {
      queryMamPage,
      queryMam: mock(async () => tailMessages),
      fetchRoomPins: mock(async () => []),
    } as unknown as BrowserXmppClient;

    const messages = ref<TimelineMessage[]>([]);
    const paging = useChannelMamPaging({
      session: ref(session),
      xmppClient: ref(xmppClient),
      activeSpaceId: ref("space"),
      activeChannelId: ref("space_room"),
      currentChannel: ref(channel),
      messages,
      firstUnseenId: ref<string | null>(null),
      timelineEl: ref(null),
      scrollDirection: ref("bottom"),
      pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""),
      clearActionError: () => {},
      normalizeError: (e) => String(e),
      pendingEchoClientIds: new Set<string>(),
      appendQueuedMessages: (timeline) => timeline,
      roomJidForChannel: () => "space_room@muc.example.com",
      isRoomAccessRequired: () => false,
      scrollToPinnedEdgeAndPin: async () => true,
      persistLastSeen: () => {},
    });

    // Initial load: tail page populates the cursor.
    await paging.loadMessages("space", "space_room");
    expect(paging.hasOlderMessages.value).toBe(true);
    paging.markInitialLatestPagePinned();

    // Trigger loadOlderMessages — the before-cursor query throws
    // item-not-found, which should reset the cursor, clear the loading
    // flag, and re-fetch the tail page silently.
    await paging.loadOlderMessages();

    // Recovery path is silent — loading flag must be false.
    expect(paging.isLoadingOlderMessages.value).toBe(false);

    // Both a `before` and a follow-up `latest` query happened.
    const calledWith = queryMamPage.mock.calls.map((c) => (c[3] as { type: string }).type);
    expect(calledWith).toContain("before");
    expect(calledWith.filter((t) => t === "latest").length).toBeGreaterThanOrEqual(2);
  });

  test("ensureMessageLoaded: item-not-found nulls cursor AND collapses hasOlderMessages", async () => {
    const tailMessages = [makeRoomMessage("m1", "older")];

    const queryMamPage = mock(async (_space: string, _channel: string, _max: number, param: { type: string }) => {
      if (param.type === "before") {
        throw new Error("stanza error: item-not-found");
      }
      return { messages: tailMessages, firstArchiveId: "arch-1", complete: false };
    });

    const xmppClient = {
      queryMamPage,
      queryMam: mock(async () => tailMessages),
      fetchRoomPins: mock(async () => []),
    } as unknown as BrowserXmppClient;

    const messages = ref<TimelineMessage[]>([]);
    const paging = useChannelMamPaging({
      session: ref(session),
      xmppClient: ref(xmppClient),
      activeSpaceId: ref("space"),
      activeChannelId: ref("space_room"),
      currentChannel: ref(channel),
      messages,
      firstUnseenId: ref<string | null>(null),
      timelineEl: ref(null),
      scrollDirection: ref("bottom"),
      pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""),
      clearActionError: () => {},
      normalizeError: (e) => String(e),
      pendingEchoClientIds: new Set<string>(),
      appendQueuedMessages: (timeline) => timeline,
      roomJidForChannel: () => "space_room@muc.example.com",
      isRoomAccessRequired: () => false,
      scrollToPinnedEdgeAndPin: async () => true,
      persistLastSeen: () => {},
    });

    await paging.loadMessages("space", "space_room");
    expect(paging.hasOlderMessages.value).toBe(true);

    // Chase a message that isn't in the tail page — triggers a before-query
    // that returns item-not-found.
    const found = await paging.ensureMessageLoaded("missing-id");
    expect(found).toBe(false);
    // Cursor null is observable indirectly via hasOlderMessages collapsing
    // so the UI's "load older" sentinel doesn't keep prompting paging that
    // would early-return on !before.
    expect(paging.hasOlderMessages.value).toBe(false);
  });
});

describe("useDmMamPaging — XEP-0313 §4.3.4 recovery", () => {
  test("loadOlderMessages: item-not-found on a before-cursor triggers cursor reset + tail-page refetch", async () => {
    const peerJid = "bob@example.com";
    const tailMessages = [makeDmMessage("dm1", "older", peerJid), makeDmMessage("dm2", "newer", peerJid)];

    const queryPersonalMamPage = mock(async (_peerJid: string, _max: number, param: { type: string }) => {
      if (param.type === "before") {
        throw new Error("stanza error: item-not-found");
      }
      return { messages: tailMessages, firstArchiveId: "arch-1", complete: false };
    });

    const xmppClient = {
      queryPersonalMamPage,
      queryPersonalMam: mock(async () => tailMessages),
    } as unknown as BrowserXmppClient;

    const messages = ref<TimelineMessage[]>([]);
    const paging = useDmMamPaging({
      session: ref(session),
      xmppClient: ref(xmppClient),
      activePeerJid: ref(peerJid),
      messages,
      firstUnseenId: ref<string | null>(null),
      loadErrorPeerJid: ref<string | null>(null),
      loadErrorMessage: ref(""),
      timelineEl: ref(null),
      scrollDirection: ref("bottom"),
      pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""),
      clearActionError: () => {},
      pendingEchoClientIds: new Set<string>(),
      appendQueuedMessages: (timeline) => timeline,
      scrollToPinnedEdgeAndPin: async () => true,
      isFeedVisible: (m) => !m.threadId || m.id === m.threadId,
      persistLastSeen: () => {},
      dmLoadErrorMessage: () => "load error",
    });

    await paging.loadMessages(peerJid);
    expect(paging.hasOlderMessages.value).toBe(true);
    paging.markInitialLatestPagePinned();

    await paging.loadOlderMessages();

    expect(paging.isLoadingOlderMessages.value).toBe(false);
    const calledWith = queryPersonalMamPage.mock.calls.map((c) => (c[2] as { type: string }).type);
    expect(calledWith).toContain("before");
    expect(calledWith.filter((t) => t === "latest").length).toBeGreaterThanOrEqual(2);
  });

  test("ensureMessageLoaded: item-not-found nulls cursor AND collapses hasOlderMessages", async () => {
    const peerJid = "bob@example.com";
    const tailMessages = [makeDmMessage("dm1", "older", peerJid)];

    const queryPersonalMamPage = mock(async (_peerJid: string, _max: number, param: { type: string }) => {
      if (param.type === "before") {
        throw new Error("stanza error: item-not-found");
      }
      return { messages: tailMessages, firstArchiveId: "arch-1", complete: false };
    });

    const xmppClient = {
      queryPersonalMamPage,
      queryPersonalMam: mock(async () => tailMessages),
    } as unknown as BrowserXmppClient;

    const messages = ref<TimelineMessage[]>([]);
    const paging = useDmMamPaging({
      session: ref(session),
      xmppClient: ref(xmppClient),
      activePeerJid: ref(peerJid),
      messages,
      firstUnseenId: ref<string | null>(null),
      loadErrorPeerJid: ref<string | null>(null),
      loadErrorMessage: ref(""),
      timelineEl: ref(null),
      scrollDirection: ref("bottom"),
      pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""),
      clearActionError: () => {},
      pendingEchoClientIds: new Set<string>(),
      appendQueuedMessages: (timeline) => timeline,
      scrollToPinnedEdgeAndPin: async () => true,
      isFeedVisible: (m) => !m.threadId || m.id === m.threadId,
      persistLastSeen: () => {},
      dmLoadErrorMessage: () => "load error",
    });

    await paging.loadMessages(peerJid);
    expect(paging.hasOlderMessages.value).toBe(true);

    const found = await paging.ensureMessageLoaded("missing-id");
    expect(found).toBe(false);
    expect(paging.hasOlderMessages.value).toBe(false);
  });
});

describe("room thread archive pages with unthreaded updates", () => {
  const room = "space_room@muc.example.com";
  const reply: LiveRoomMessage = {
    type: "message", roomJid: room, fromJid: `${room}/bob`, nick: "bob",
    createdAt: "2026-09-25T10:00:00Z", createdAtSource: "archive", body: "original",
    id: "reply", stanzaId: "reply", stanzaIdBy: room, reactionTargetId: "reply",
    wireIds: ["client-id"], threadId: "root",
  };
  const edit: LiveRoomMessage = {
    ...reply, id: "edit", stanzaId: "edit", threadId: undefined,
    replacesId: "client-id", body: "edited offline",
  };

  function harness(queryMamThreadPage: BrowserXmppClient["queryMamThreadPage"]) {
    const messages = ref<TimelineMessage[]>([]);
    const activeChannelId = ref("space_room");
    const pendingUpdates = new ChannelPendingUpdates();
    const live = useChannelLiveMerge({
      pendingUpdates, session: ref(session), messages, activeChannelId,
      pendingEchoClientIds: new Set(), scrollToPinnedEdgeAndPin: async () => true,
      isPinnedAtEdge: ref(false), persistLastSeen: () => {},
    });
    const paging = useChannelMamPaging({
      pendingUpdates, session: ref(session), messages,
      xmppClient: ref({ queryMamThreadPage } as BrowserXmppClient),
      activeSpaceId: ref("space"), activeChannelId,
      currentChannel: ref(channel), firstUnseenId: ref(null), timelineEl: ref(null),
      scrollDirection: ref("bottom"), pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""), clearActionError: () => {}, normalizeError: String,
      pendingEchoClientIds: new Set(), appendQueuedMessages: (timeline) => timeline,
      roomJidForChannel: () => room, isRoomAccessRequired: () => false,
      scrollToPinnedEdgeAndPin: async () => true, persistLastSeen: () => {},
    });
    return { messages, paging, live };
  }

  test("backfill reaches the first visible reply even when the newest page holds only edits", async () => {
    const { paging, messages } = harness(async (_space, _channel, _thread, _limit, page) =>
      page?.type === "before" && page.before === "archive-edit"
        ? { messages: [reply], complete: true }
        : { messages: [edit], firstArchiveId: "archive-edit", complete: false });
    await paging.backfillThread("root");
    expect(messages.value.map((row) => row.body)).toEqual(["edited offline"]);
    expect(paging.threadHasOlder.value.root).toBe(false);
  });

  const reaction: LiveRoomMessage = {
    ...reply, id: "reaction", stanzaId: "reaction", threadId: undefined, body: "",
    _reactionTarget: "reply", _reactionEmojis: ["👍"], nick: "carol",
  };

  test("repeated toggles on one unloaded reply do not evict another reply's reaction", async () => {
    const other = { ...reply, id: "other", stanzaId: "other", reactionTargetId: "other", wireIds: [] };
    const toggles = Array.from({ length: 100 }, (_, index) => ({
      ...reaction, id: `toggle-${index}`, stanzaId: `toggle-${index}`, _reactionTarget: "other",
      _reactionEmojis: index % 2 ? ["❤️"] : [],
    }));
    const { paging, messages } = harness(async (_space, _channel, _thread, _limit, page) => {
      if (page?.type !== "before") return { messages: toggles, firstArchiveId: "newest", complete: false };
      if (page.before === "newest") return { messages: [reaction], firstArchiveId: "middle", complete: false };
      return { messages: [reply, other], complete: true };
    });
    await paging.backfillThread("root");
    expect(messages.value.find((row) => row.id === "reply")?.reactions).toEqual({ "👍": ["carol"] });
    expect(messages.value.find((row) => row.id === "other")?.reactions).toEqual({ "❤️": ["carol"] });
  });

  test("replays a newer reaction when its older target arrives after a mixed page", async () => {
    const newer = { ...reply, id: "newer", stanzaId: "newer", reactionTargetId: "newer", wireIds: [] };
    const { paging, messages } = harness(async (_space, _channel, _thread, _limit, page) => {
      if (page?.type !== "before") return { messages: [newer, reaction], firstArchiveId: "mixed", complete: false };
      if (page.before === "mixed") {
        return { messages: [{ ...reaction, _reactionEmojis: ["🤔"] }], firstArchiveId: "older", complete: false };
      }
      return { messages: [reply], complete: true };
    });

    await paging.backfillThread("root");
    expect(messages.value.map((row) => row.id)).toEqual(["newer"]);
    await paging.loadOlderThreadMessages("root");
    expect(messages.value.find((row) => row.id === "reply")?.reactions).toEqual({ "👍": ["carol"] });
    expect(paging.threadHasOlder.value.root).toBe(false);
  });

  test("a live replacement during paging wins over the pending archived reaction", async () => {
    const { paging, messages, live } = harness(async (_space, _channel, _thread, _limit, page) => {
      if (page?.type !== "before") return { messages: [reaction], firstArchiveId: "archive-reaction", complete: false };
      live.applyReaction("reply", "carol", ["🎉"], `${room}/carol`);
      return { messages: [reply], complete: true };
    });
    await paging.backfillThread("root");
    expect(messages.value[0]?.reactions).toEqual({ "🎉": ["carol"] });
  });

  test("a thread full of edits stops after three pages and resumes only on demand", async () => {
    let count = 0;
    const { paging, messages } = harness(async (_space, _channel, _thread, max, page) => {
      expect(max).toBe(30);
      if (++count < 4) return { messages: [edit], firstArchiveId: String(count), complete: false };
      expect(page).toEqual({ type: "before", before: "3" });
      return { messages: [reply], complete: true };
    });
    await paging.backfillThread("root");
    await paging.backfillThread("root");
    expect(count).toBe(3);
    expect(paging.threadHasOlder.value.root).toBe(true);
    await paging.loadOlderThreadMessages("root");
    expect(messages.value[0]?.body).toBe("edited offline");
  });

  test("a cyclic archive cursor stops automatic loading", async () => {
    const cursors: string[] = [];
    const { paging } = harness(async (_space, _channel, _thread, _limit, page) => {
      cursors.push(page?.type === "before" ? page.before : "latest");
      if (cursors.length > 3) throw new Error("cursor cycle");
      return { messages: [edit], firstArchiveId: cursors.length === 2 ? "b" : "a", complete: false };
    });
    await paging.backfillThread("root");
    expect(cursors).toEqual(["latest", "a", "b"]);
    expect(paging.threadHasOlder.value.root).toBe(false);
  });

  test("a reset between pages drops pending updates and stale results", async () => {
    const { paging, messages, live } = harness(async (_space, _channel, _thread, _limit, page) => {
      if (page?.type !== "before") return { messages: [reaction], firstArchiveId: "a", complete: false };
      paging.reset();
      return { messages: [reply], complete: true };
    });
    await paging.backfillThread("root");
    expect(messages.value).toHaveLength(0);
    expect(paging.threadHasOlder.value).toEqual({});
    live.handleRoomMessage(reply);
    expect(messages.value[0]?.reactions).toBeUndefined();
  });

  test("an already loaded reply counts as a visible page and stops backfill", async () => {
    const query = mock(async () => ({ messages: [reply], firstArchiveId: "older", complete: false }));
    const { paging, live } = harness(query);
    live.handleRoomMessage(reply);
    await paging.backfillThread("root");
    expect(query).toHaveBeenCalledTimes(1);
    expect(paging.threadHasOlder.value.root).toBe(true);
  });

  test("the older sentinel cannot race an automatic follow-up", async () => {
    let requests = 0;
    const { paging, messages } = harness(async (_space, _channel, _thread, _limit, page) => {
      requests++;
      if (page?.type !== "before") return { messages: [edit], firstArchiveId: "a", complete: false };
      if (requests === 2) await paging.loadOlderThreadMessages("root");
      return { messages: [reply], complete: true };
    });
    await paging.backfillThread("root");
    expect(requests).toBe(2);
    expect(messages.value[0]?.body).toBe("edited offline");
  });

  test("an older same-second toggle cannot replace a reaction on a resident reply", async () => {
    const { paging, messages, live } = harness(async (_space, _channel, _thread, _limit, page) =>
      page?.type === "before"
        ? { messages: [{ ...reaction, _reactionEmojis: ["🤔"] }], complete: true }
        : { messages: [reaction], firstArchiveId: "a", complete: false });
    live.handleRoomMessage(reply);
    await paging.backfillThread("root");
    expect(messages.value[0]?.reactions).toEqual({ "👍": ["carol"] });
  });
});

describe("recent channel archive pages", () => {
  function row(id: string): LiveRoomMessage {
    return { ...makeRoomMessage(id, id), archiveId: "uid-" + id, createdAt: "2026-07-01T10:00:00Z" };
  }

  function harness(queryMamPage: BrowserXmppClient["queryMamPage"], login = session) {
    const messages = ref<TimelineMessage[]>([]);
    const activeChannelId = ref("a");
    const auth = ref({ ...login });
    const paging = useChannelMamPaging({
      session: auth, messages, xmppClient: ref({ queryMamPage, accountKey: login.account_key } as BrowserXmppClient),
      activeSpaceId: ref("space"), activeChannelId,
      currentChannel: ref(channel), firstUnseenId: ref(null), timelineEl: ref(null),
      scrollDirection: ref("bottom"), pinnedEdgeScroller: { cancelSettleLock: () => {} },
      actionError: ref(""), clearActionError: () => {}, normalizeError: String,
      pendingEchoClientIds: new Set(), appendQueuedMessages: (timeline) => timeline,
      roomJidForChannel: (id) => id + "@muc.example.com", isRoomAccessRequired: () => false,
      scrollToPinnedEdgeAndPin: async () => true, persistLastSeen: () => {},
    });
    function open(id = "a") {
      paging.reset();
      activeChannelId.value = id;
      return paging.loadMessages("space", id);
    }
    return { open, auth, paging, messages };
  }

  test("a fresh timeline waits for archive access before showing a saved page", async () => {
    const previous = globalThis.indexedDB;
    globalThis.indexedDB = new IDBFactory();
    try {
      const account = await seedAccount("https://example.com", "alice@example.com", "tok");
      const login = { ...wireSession("tok", account.bareJid), account_key: account.key };
      await writeRoomPage(login, "a@muc.example.com", {
        messages: [row("a")], firstArchiveId: "uid-a", lastArchiveId: "uid-a", complete: true,
      });
      const query = mock(async (_space, _id, _limit, cursor) => {
        expect(messages.value).toHaveLength(0);
        expect(cursor).toEqual({ type: "after", after: "uid-a" });
        return { messages: [], complete: true };
      });
      const { messages, open } = harness(query, login);
      expect(await open()).toBe("loaded");
      expect(query).toHaveBeenCalledTimes(1);
      expect(messages.value.map(m => m.body)).toEqual(["a"]);
    } finally {
      globalThis.indexedDB = previous;
    }
  });

  test("returning applies only new archive events and retains the older cursor", async () => {
    const query = mock(async (_space, id, _max, param) => {
      if (param.type === "after") {
        return param.after === "uid-a"
          ? { messages: [{ ...row("edit"), replacesId: "a", body: "edited" }], lastArchiveId: "uid-edit", complete: true }
          : { messages: [], complete: true };
      }
      return { messages: [row(id)], firstArchiveId: "uid-" + id, lastArchiveId: "uid-" + id, complete: false };
    });
    const { open, auth, paging, messages } = harness(query);
    await open();
    await open("b");
    await open();
    await open();
    expect(messages.value.map(m => m.body)).toEqual(["edited"]);
    expect(paging.hasOlderMessages.value).toBe(true);
    await paging.loadOlderMessages();
    auth.value.session_id = "new";
    await open();
    expect(query.mock.calls.map(call => call[3])).toEqual([
      { type: "latest" }, { type: "latest" }, { type: "after", after: "uid-a" },
      { type: "after", after: "uid-edit" }, { type: "before", before: "uid-a" }, { type: "latest" },
    ]);
  });

  for (const reason of ["expired", "gap", "denied"]) {
    test("return after " + reason, async () => {
      const query = mock(async (_space, _id, _max, param) => {
        if (param.type === "after") {
          if (reason === "gap") return { messages: [row("partial")], complete: false };
          throw new Error(reason === "expired" ? "stanza error: item-not-found" : "forbidden");
        }
        return { messages: [row("tail")], lastArchiveId: "uid-tail", complete: true };
      });
      const { open, messages } = harness(query);
      await open();
      expect(await open()).toBe(reason === "denied" ? "failed" : "loaded");
      expect(query).toHaveBeenCalledTimes(reason === "denied" ? 2 : 3);
      expect(messages.value.map(m => m.id)).toEqual(reason === "denied" ? [] : ["tail"]);
    });
  }

  test("a cold visit loads one small page and leaves an empty filtered feed pageable", async () => {
    const query = mock(async (_space, _id, _max, param) => {
      if (param.type === "before") return { messages: [row("root")], complete: true };
      return { messages: [{ ...row("reply"), threadId: "root" }], firstArchiveId: "uid-reply", complete: false };
    });
    const { open, paging } = harness(query);
    await open();
    expect(query).toHaveBeenCalledTimes(1);
    expect(query).toHaveBeenCalledWith("space", "a", 30, { type: "latest" });
    await paging.loadOlderMessages();
    expect(query).toHaveBeenCalledWith("space", "a", 30, { type: "before", before: "uid-reply" });
  });

  test("trimming advances the older boundary and the least recently used room expires", async () => {
    const query = mock(async (_space, _id, _max, param) => {
      if (param.type === "after") return { messages: [row("30")], lastArchiveId: "uid-30", complete: true };
      return { messages: Array.from({ length: 30 }, (_, i) => row(String(i))),
        firstArchiveId: "uid-0", lastArchiveId: "uid-29", complete: true };
    });
    const { open, paging, messages } = harness(query);
    await open();
    await open();
    expect(messages.value).toHaveLength(30);
    await paging.loadOlderMessages();
    expect(query.mock.calls.at(-1)?.[3]).toEqual({ type: "before", before: "uid-1" });
    for (let i = 0; i < 12; i++) await open(String(i));
    await open();
    expect(query.mock.calls.at(-1)?.[3]).toEqual({ type: "latest" });
  });
});

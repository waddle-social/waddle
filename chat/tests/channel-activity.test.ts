import { describe, expect, test } from "bun:test";
import { effectScope, nextTick, ref } from "vue";
import { useChannelMessages } from "../src/channels/messages";
import type { WaddleSession } from "../src/lib/server-auth";
import type { LiveRoomMessage, RoomActivityEvent } from "../src/lib/xmpp-client";
import { createStorageMock } from "./helpers/mock-browser-storage";
import { handlerStubs } from "./helpers/xmpp-client-mock";

function session(partial: Partial<WaddleSession> = {}): WaddleSession {
  return {
    username: "alice",
    jid: "alice@example.com",
    session_id: "s1",
    user_id: "u1",
    avatar_url: null,
    xmpp_localpart: "alice",
    xmpp_websocket_url: "wss://example.com/xmpp",
    is_expired: false,
    expires_at: null,
    ...partial,
  };
}

describe("channel activity", () => {
  test("does not count off-room self broadcast mentions as Home mention activity", async () => {
    let onActivity: ((event: RoomActivityEvent) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setActivityHandler(handler: (event: RoomActivityEvent) => void) {
            onActivity = handler;
          },
        } as never),
        ref("team"),
        ref("general"),
        ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "alice",
        authorRealJid: "alice@example.com",
        body: "self broadcast",
        broadcastMention: "everyone",
      });

      // Our own message, sent from another device, is not new activity.
      expect(messaging.activeChannels.value.has("random@conference.example.com")).toBe(false);
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();

      // Neither is a catch-up re-emission of someone else's message.
      onActivity?.({ roomJid: "random@conference.example.com", nick: "bob", body: "old", fromArchive: true });
      expect(messaging.activeChannels.value.has("random@conference.example.com")).toBe(false);

      // Our own message under another nick is still ours: identity is the real JID.
      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "alice-laptop",
        authorRealJid: "alice@example.com",
        body: "self broadcast from a renamed occupant",
        broadcastMention: "everyone",
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({});

      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "wrong alice",
        mentions: ["xmpp:alice@other.example.com"],
      });

      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();

      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "personal mention",
        mentions: ["xmpp:alice@example.com"],
      });

      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 1,
      });
      expect(messaging.lastMentionActivity.value?.nick).toBe("bob");

      messaging.clearChannelActivity("random@conference.example.com/bob");
      expect(messaging.activeChannels.value.has("random@conference.example.com")).toBe(false);
      expect(messaging.mentionedChannelCounts.value).toEqual({});

      // Someone else holding our username as their nick is not us.
      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "alice",
        authorRealJid: "mallory@example.com",
        stanzaId: "nick-impostor",
        body: "broadcast from another account",
        broadcastMention: "everyone",
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 1,
      });
    } finally {
      scope.stop();
    }
  });

  test("catch-up re-emissions record missed mentions exactly once and never notify", async () => {
    let onActivity: ((event: RoomActivityEvent) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;

    try {
      cleanupDocument = installHiddenDocument();
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setActivityHandler(handler: (event: RoomActivityEvent) => void) {
              onActivity = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      const missedMention: RoomActivityEvent = {
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "missed @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-missed",
        fromArchive: true,
      };
      // A mention missed while disconnected has no other path to the
      // badge (the server inbox tracks unread only) — it must record.
      onActivity?.(missedMention);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 1,
      });
      // ...but a replayed banner is spam: archive decodes never notify.
      expect(messaging.pendingNotificationActivities.value).toHaveLength(0);

      // A second re-emission of the same stanza-id cannot inflate.
      onActivity?.(missedMention);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 1,
      });

      // Live-then-archive: the live copy records (and notifies), the
      // catch-up twin sharing the stanza-id dedupes.
      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "live @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-live",
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 2,
      });

      // A different room may legitimately assign the same stanza ID.
      const otherRoomMention = {
        ...missedMention,
        roomJid: "random@conference.other.example.test",
      };
      onActivity?.(otherRoomMention);
      onActivity?.(otherRoomMention);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 2,
        "random@conference.other.example.test": 1,
      });
      onActivity?.({ ...missedMention, roomJid: "random@CONFERENCE.EXAMPLE.COM" });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 2,
        "random@conference.other.example.test": 1,
      });
      expect(messaging.pendingNotificationActivities.value).toHaveLength(1);
      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "live @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-live",
        fromArchive: true,
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 2,
        "random@conference.other.example.test": 1,
      });
      expect(messaging.pendingNotificationActivities.value).toHaveLength(1);

      // An unstamped archive row cannot be deduplicated against its live
      // twin — it must not risk inflating the count.
      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "unstamped @alice",
        mentions: ["xmpp:alice@example.com"],
        fromArchive: true,
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 2,
        "random@conference.other.example.test": 1,
      });
    } finally {
      cleanupDocument?.();
      scope.stop();
    }
  });

  test("counts current-room hidden personal mentions by bare JID, not localpart", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;

    try {
      cleanupDocument = installHiddenDocument();
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setMessageHandler(handler: (message: LiveRoomMessage) => void) {
              onMessage = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "wrong-domain",
        body: "wrong alice",
        mentions: ["alice@other.example.com"],
      }));

      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();

      onMessage?.(roomMessage({
        id: "exact-jid",
        body: "right alice",
        mentions: ["xmpp:alice@example.com"],
      }));

      expect(messaging.mentionedChannelCounts.value).toEqual({
        "general@conference.example.com": 1,
      });
      expect(messaging.lastMentionActivity.value?.body).toBe("right alice");
      const notificationActivity = messaging.pendingNotificationActivities.value.at(-1);
      expect(notificationActivity?.roomJid).toBe("general@conference.example.com");
      expect(notificationActivity?.nick).toBe("bob");
      expect(notificationActivity?.body).toBe("right alice");
      expect(notificationActivity?.mentions).toEqual(["xmpp:alice@example.com"]);
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("archive re-emissions never re-badge a mention seen live with the tab visible", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    let onActivity: ((event: RoomActivityEvent) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;

    try {
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setMessageHandler(handler: (message: LiveRoomMessage) => void) {
              onMessage = handler;
            },
            setActivityHandler(handler: (event: RoomActivityEvent) => void) {
              onActivity = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      // Tab visible: the mention renders in the open channel — seen, no
      // badge, but it must be ACCOUNTED for later re-emissions.
      onMessage?.(roomMessage({
        id: "m-seen",
        body: "hi @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-seen",
      }));
      expect(messaging.mentionedChannelCounts.value).toEqual({});

      cleanupDocument = installHiddenDocument();

      // Catch-up re-emission of the SAME stanza after a server restart,
      // tab now hidden — via the focused-room route...
      onMessage?.(roomMessage({
        id: "m-seen",
        body: "hi @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-seen",
        createdAtSource: "archive",
      }));
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.pendingNotificationActivities.value).toHaveLength(0);

      // ...and via the activity route (user switched rooms meanwhile).
      onActivity?.({
        roomJid: "general@conference.example.com",
        nick: "bob",
        body: "hi @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-seen",
        fromArchive: true,
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({});

      // Seeing an ID in one room cannot account for another room's ID.
      onActivity?.({
        roomJid: "general@conference.other.example.test",
        nick: "bob",
        body: "different room, same id",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-seen",
        fromArchive: true,
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "general@conference.other.example.test": 1,
      });

      // A genuinely-missed focused-room mention (archive-only, never seen
      // live) still records exactly once, without a banner.
      onMessage?.(roomMessage({
        id: "m-missed",
        body: "missed @alice",
        mentions: ["xmpp:alice@example.com"],
        stanzaId: "sid-missed",
        createdAtSource: "archive",
      }));
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "general@conference.example.com": 1,
        "general@conference.other.example.test": 1,
      });
      expect(messaging.pendingNotificationActivities.value).toHaveLength(0);
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("a mention in a thread reply alerts and records even with the channel on screen and focused", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    try {
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setMessageHandler(handler: (message: LiveRoomMessage) => void) {
              onMessage = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();
      const mention = { mentions: ["xmpp:alice@example.com"] };

      // In the feed, on screen: seen, nothing to alert.
      onMessage?.(roomMessage({ id: "feed-1", body: "@alice", stanzaId: "sid-feed", ...mention }));
      // A plain thread reply is not a mention.
      onMessage?.(roomMessage({ id: "reply-0", body: "reply", stanzaId: "sid-reply-0", threadId: "root-1" }));
      expect(messaging.pendingNotificationActivities.value).toHaveLength(0);
      expect(messaging.mentionedChannelCounts.value).toEqual({});

      // The feed hides thread replies: the mention would otherwise vanish.
      onMessage?.(roomMessage({ id: "reply-1", body: "@alice", stanzaId: "sid-reply-1", threadId: "root-1", ...mention }));
      expect(messaging.pendingNotificationActivities.value).toHaveLength(1);
      expect(messaging.pendingNotificationActivities.value[0]).toMatchObject({
        stanzaId: "sid-reply-1",
        threadId: "root-1",
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({ "general@conference.example.com": 1 });
    } finally {
      scope.stop();
    }
  });

  test("counts a selected remote room in a hidden tab and queues one alert", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;

    try {
      cleanupDocument = installHiddenDocument();
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setMessageHandler(handler: (message: LiveRoomMessage) => void) {
              onMessage = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@rooms.remote.test", remoteHost: "rooms.remote.test" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "plain-hidden",
        roomJid: "general@rooms.remote.test",
        body: "plain update",
        stanzaId: "stanza-plain-hidden",
      }));

      expect(messaging.liveUnreadCounts.value.get("general@rooms.remote.test")).toBe(1);
      expect(messaging.pendingNotificationActivities.value).toHaveLength(1);
      expect(messaging.pendingNotificationActivities.value.at(-1)).toMatchObject({
        roomJid: "general@rooms.remote.test",
        nick: "bob",
        body: "plain update",
        stanzaId: "stanza-plain-hidden",
      });
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("records previous-room messages as Home activity when no channel is active", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setMessageHandler(handler: (message: LiveRoomMessage) => void) {
            onMessage = handler;
          },
        } as never),
        ref("team"),
        ref(null),
        ref(null),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      cleanupDocument = installHiddenDocument();
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "home-activity",
        body: "right alice from previous room",
        mentions: ["xmpp:alice@example.com"],
      }));

      expect(messaging.messages.value).toEqual([]);
      expect(messaging.activeChannels.value.has("general@conference.example.com")).toBe(true);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "general@conference.example.com": 1,
      });
      expect(messaging.lastMentionActivity.value?.body).toBe("right alice from previous room");
      const notificationActivity = messaging.pendingNotificationActivities.value.at(-1);
      expect(notificationActivity?.roomJid).toBe("general@conference.example.com");
      expect(notificationActivity?.nick).toBe("bob");
      expect(notificationActivity?.body).toBe("right alice from previous room");
      expect(notificationActivity?.mentions).toEqual(["xmpp:alice@example.com"]);
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("records previous-room hidden plain messages as foreground notification candidates", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setMessageHandler(handler: (message: LiveRoomMessage) => void) {
            onMessage = handler;
          },
        } as never),
        ref("team"),
        ref(null),
        ref(null),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      cleanupDocument = installHiddenDocument();
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "home-activity-plain",
        body: "plain update from previous room",
        stanzaId: "stanza-previous-plain",
      }));

      expect(messaging.messages.value).toEqual([]);
      expect(messaging.activeChannels.value.has("general@conference.example.com")).toBe(true);
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.pendingNotificationActivities.value.at(-1)).toMatchObject({
        roomJid: "general@conference.example.com",
        nick: "bob",
        body: "plain update from previous room",
        stanzaId: "stanza-previous-plain",
      });
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("does not record inactive-room corrections as new Home activity", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setMessageHandler(handler: (message: LiveRoomMessage) => void) {
            onMessage = handler;
          },
        } as never),
        ref("team"),
        ref(null),
        ref(null),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "edited-message",
        body: "edited right alice from previous room",
        mentions: ["xmpp:alice@example.com"],
        replacesId: "original-message",
      }));

      expect(messaging.messages.value).toEqual([]);
      expect(messaging.activeChannels.value.size).toBe(0);
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();
    } finally {
      scope.stop();
    }
  });

  test("records selected-channel messages as Home activity while DM mode owns the chat pane", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setMessageHandler(handler: (message: LiveRoomMessage) => void) {
            onMessage = handler;
          },
        } as never),
        ref("team"),
        ref("general"),
        ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
        undefined,
        ref(false),
      )
    );

    try {
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "dm-mode-mention",
        body: "right alice while in DM",
        mentions: ["xmpp:alice@example.com"],
      }));

      expect(messaging.messages.value).toEqual([]);
      expect(messaging.activeChannels.value.has("general@conference.example.com")).toBe(true);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "general@conference.example.com": 1,
      });
      expect(messaging.lastMentionActivity.value?.body).toBe("right alice while in DM");
    } finally {
      scope.stop();
    }
  });

  test("validates live retraction sender identity and moderation stanza target", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setMessageHandler(handler: (message: LiveRoomMessage) => void) {
            onMessage = handler;
          },
        } as never),
        ref("team"),
        ref("general"),
        ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      messaging.messages.value = [{
        id: "client-id",
        wireIds: ["target-room-stanza"],
        replyableId: "target-room-stanza",
        author: "bob",
        authorJid: "general@conference.example.com/bob",
        authorOccupantJid: "general@conference.example.com/bob",
        body: "keep me",
        createdAt: "2026-05-08T13:00:00Z",
        isSelf: false,
        markup: [{ type: "span", start: 0, end: 4, styles: ["strong"] }],
        references: [{ type: "data", uri: "https://example.com", begin: 0, end: 4 }],
        sharedFiles: [{ url: "https://example.com/file.png", disposition: "inline" }],
        extensionAnnotations: [],
        mentions: ["alice@example.com"],
        broadcastMention: "here",
      }];

      onMessage?.(roomMessage({
        id: "spoofed-retract",
        nick: "mallory",
        fromJid: "general@conference.example.com/mallory",
        body: "",
        retractsId: "target-room-stanza",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBeUndefined();

      onMessage?.(roomMessage({
        id: "wrong-id-retract",
        nick: "bob",
        fromJid: "general@conference.example.com/bob",
        body: "",
        retractsId: "client-id",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBeUndefined();

      onMessage?.(roomMessage({
        id: "valid-retract",
        nick: "bob",
        fromJid: "general@conference.example.com/bob",
        body: "",
        retractsId: "target-room-stanza",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBe(true);
      expect(messaging.messages.value[0]?.markup).toBeUndefined();
      expect(messaging.messages.value[0]?.references).toBeUndefined();
      expect(messaging.messages.value[0]?.sharedFiles).toBeUndefined();
      expect(messaging.messages.value[0]?.extensionAnnotations).toBeUndefined();
      expect(messaging.messages.value[0]?.mentions).toBeUndefined();
      expect(messaging.messages.value[0]?.broadcastMention).toBeUndefined();

      messaging.messages.value = [{
        id: "client-id-2",
        wireIds: ["target-room-stanza-2"],
        replyableId: "target-room-stanza-2",
        author: "carol",
        authorJid: "general@conference.example.com/carol",
        authorOccupantJid: "general@conference.example.com/carol",
        body: "moderate me",
        createdAt: "2026-05-08T13:01:00Z",
        isSelf: false,
      }];

      onMessage?.(roomMessage({
        id: "wrong-target-moderation",
        nick: "unknown",
        fromJid: "general@conference.example.com",
        body: "",
        retractsId: "client-id-2",
        moderationTargetId: "client-id-2",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBeUndefined();

      onMessage?.(roomMessage({
        id: "spoofed-moderation",
        nick: "mallory",
        fromJid: "general@conference.example.com/mallory",
        body: "",
        retractsId: "target-room-stanza-2",
        moderationTargetId: "target-room-stanza-2",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBeUndefined();

      onMessage?.(roomMessage({
        id: "valid-moderation",
        nick: "unknown",
        fromJid: "general@conference.example.com",
        body: "",
        retractsId: "target-room-stanza-2",
        moderationTargetId: "target-room-stanza-2",
      }));
      expect(messaging.messages.value[0]?.isRetracted).toBe(true);
    } finally {
      scope.stop();
    }
  });

  test("queues every hidden plain message in a burst for foreground notification", async () => {
    let onMessage: ((message: LiveRoomMessage) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    let cleanupDocument: (() => void) | null = null;

    try {
      cleanupDocument = installHiddenDocument();
      const messaging = scope.run(() =>
        useChannelMessages(
          ref(session()),
          ref({
            ...handlerStubs(),
            setMessageHandler(handler: (message: LiveRoomMessage) => void) {
              onMessage = handler;
            },
          } as never),
          ref("team"),
          ref("general"),
          ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
          String,
          actionError,
          () => {
            actionError.value = "";
          },
        )
      );
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onMessage?.(roomMessage({
        id: "burst-1",
        body: "first",
        stanzaId: "stanza-burst-1",
      }));
      onMessage?.(roomMessage({
        id: "burst-2",
        body: "second",
        stanzaId: "stanza-burst-2",
      }));

      expect(messaging.pendingNotificationActivities.value.map((event) => event.stanzaId)).toEqual([
        "stanza-burst-1",
        "stanza-burst-2",
      ]);
    } finally {
      scope.stop();
      cleanupDocument?.();
    }
  });

  test("counts remote live messages once, including mentions, until read", () => {
    const jid = "general@rooms.remote.test";
    let receive!: (event: RoomActivityEvent) => void;
    const scope = effectScope();
    const messaging = scope.run(() => useChannelMessages(
      ref(session()), ref({ ...handlerStubs(), setActivityHandler(handler: typeof receive) { receive = handler; } } as never),
      ref(null), ref(null), ref(null), String, ref(""), () => {},
    ))!;
    try {
      const event = { roomJid: jid, nick: "bob", body: "hello" };
      receive({ ...event, stanzaId: "1" });
      receive({ ...event, stanzaId: "2", mentions: ["xmpp:alice@example.com"] });
      receive({ ...event, stanzaId: "3" });
      receive({ ...event, stanzaId: "3" });
      receive({ ...event, stanzaId: "4", fromArchive: true });
      receive({ ...event, stanzaId: "5", authorRealJid: session().jid });
      expect(messaging.liveUnreadCounts.value.get(jid)).toBe(3);
      expect(messaging.mentionedChannelCounts.value[jid]).toBe(1);
      messaging.clearChannelActivity(jid);
      expect(messaging.liveUnreadCounts.value.has(jid)).toBe(false);
    } finally {
      scope.stop();
    }
  });

  test("reload and account changes preserve only this account's unread rooms and mentions", () => {
    const original = globalThis.window;
    const storage = createStorageMock();
    const browser = Object.assign(new EventTarget(), { sessionStorage: storage });
    globalThis.window = browser as unknown as Window & typeof globalThis;
    const remote = "general@rooms.rawkode.chat";
    const home = "general@rooms.example.com";
    let receive!: (event: RoomActivityEvent) => void;
    let scope = effectScope();
    function load(accountKey = "0123456789abcdef") {
      scope.stop();
      scope = effectScope();
      return scope.run(() => useChannelMessages(
        ref(session()), ref({ ...handlerStubs(), accountKey, setActivityHandler(handler: typeof receive) { receive = handler; } } as never),
        ref(null), ref(null), ref(null), String, ref(""), () => {},
      ))!;
    }
    try {
      load();
      const event = { roomJid: remote, nick: "bob", body: "private text", stanzaId: "1" };
      receive({ ...event, roomJid: home });
      receive({ ...event, roomJid: home, stanzaId: "2" });
      receive(event);
      const mention = { ...event, stanzaId: "2", mentions: ["xmpp:alice@example.com"] };
      receive(mention);
      browser.dispatchEvent(new Event("pagehide"));
      expect(storage.getItem(storage.key(0)!)).not.toContain("private text");
      expect(load("fedcba9876543210").liveUnreadCounts.value.size).toBe(0);
      const restored = load();
      receive(event);
      receive({ ...mention, fromArchive: true });
      restored.reconcileRoomActivity(home, "1", 0, true);
      expect(restored.liveUnreadCounts.value.get(home)).toBe(2);
      restored.reconcileRoomActivity(home, "2", 1, false);
      expect(restored.liveUnreadCounts.value.get(home)).toBe(1);
      restored.reconcileRoomActivity(home, "2", 0, true);
      expect(restored.liveUnreadCounts.value.has(home)).toBe(false);
      expect(restored.mentionedChannelCounts.value[remote]).toBe(1);
      const displayed = { stanzaId: "2", stanzaIdBy: remote };
      restored.acknowledgeRoomActivity(remote + "/bob", displayed);
      restored.acknowledgeRoomActivity(remote, { ...displayed, stanzaIdBy: home });
      restored.acknowledgeRoomActivity(remote, { ...displayed, stanzaId: "1" });
      expect(restored.liveUnreadCounts.value.get(remote)).toBe(2);
      restored.acknowledgeRoomActivity(remote, displayed);
      expect(restored.mentionedChannelCounts.value).toEqual({});
      receive({ ...mention, stanzaId: "3" });
      load("fedcba9876543210");
      const returned = load();
      expect(returned.mentionedChannelCounts.value[remote]).toBe(1);
      returned.reconcileRoomActivity(remote, "3", 0, false);
      browser.dispatchEvent(new Event("pagehide"));
      expect(load().liveUnreadCounts.value.size).toBe(0);
    } finally {
      scope.stop();
      globalThis.window = original;
    }
  });

  test("disconnect clears live Home activity state", async () => {
    let onActivity: ((event: RoomActivityEvent) => void) | null = null;
    const actionError = ref("");
    const scope = effectScope();
    const messaging = scope.run(() =>
      useChannelMessages(
        ref(session()),
        ref({
          ...handlerStubs(),
          setActivityHandler(handler: (event: RoomActivityEvent) => void) {
            onActivity = handler;
          },
        } as never),
        ref("team"),
        ref("general"),
        ref({ id: "general", name: "General", jid: "general@conference.example.com" }),
        String,
        actionError,
        () => {
          actionError.value = "";
        },
      )
    );

    try {
      if (!messaging) throw new Error("channel messages composable did not initialize");
      await nextTick();

      onActivity?.({
        roomJid: "random@conference.example.com",
        nick: "bob",
        body: "personal mention",
        mentions: ["xmpp:alice@example.com"],
      });
      expect(messaging.activeChannels.value.size).toBe(1);
      expect(messaging.mentionedChannelCounts.value).toEqual({
        "random@conference.example.com": 1,
      });

      messaging.disconnect();

      expect(messaging.activeChannels.value.size).toBe(0);
      expect(messaging.mentionedChannelCounts.value).toEqual({});
      expect(messaging.lastMentionActivity.value).toBeNull();
    } finally {
      scope.stop();
    }
  });
});

function roomMessage(partial: Partial<LiveRoomMessage>): LiveRoomMessage {
  return {
    id: "message-1",
    roomJid: "general@conference.example.com",
    nick: "bob",
    body: "hello",
    createdAt: "2026-05-08T13:00:00Z",
    type: "message",
    ...partial,
  };
}

function installHiddenDocument(): () => void {
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {
      hasFocus: () => false,
      visibilityState: "hidden",
    },
  });
  return () => {
    if (original) {
      Object.defineProperty(globalThis, "document", original);
    } else {
      delete (globalThis as { document?: unknown }).document;
    }
  };
}

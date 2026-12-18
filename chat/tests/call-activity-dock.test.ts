import { afterEach, describe, expect, mock, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { createSSRApp, getCurrentScope, h, nextTick, shallowReactive, type EffectScope } from "vue";
import { parse, compileScript } from "vue/compiler-sfc";
import { renderToString } from "vue/server-renderer";
import ts from "typescript";
import {
  buildCallActivityDockEntries,
  callActivityDockAction,
  callActivityDockSelection,
  sortCallActivityDockEntries,
} from "../src/lib/calls/call-activity-dock";
import {
  activeChannelRailCallCount,
  activeDmRailCallCount,
} from "../src/lib/calls/call-rail-counts";
import {
  $callState,
  clearCallState,
} from "../src/lib/calls/call-store";
import {
  $callCamEnabled,
  $callConnecting,
  $callMicEnabled,
} from "../src/lib/calls/call-controls";
import { $callUiMode } from "../src/lib/calls/ui-mode";
import { applyMucCallPresence, clearMucCallParticipants, $mucCallMedia, $mucCallParticipants } from "../src/lib/calls/muc-call-presence";
import {
  clearAllMucCallSessionCacheForTests,
  markMucCallSessionTerminatePending,
} from "../src/lib/calls/muc-call-session-cache";
import { clearDmCallActivities, $dmCallActivities } from "../src/lib/calls/dm-call-activity";
import type { DmCallActivity } from "../src/lib/calls/dm-call-activity";
import type { CallState, LiveKitJoin } from "../src/lib/calls/types";
import { loadAppChunk } from "../src/lib/app-chunk";
import { useServiceWorkerUpdate } from "../src/shell/service-worker-update";
import { connectionStore } from "../src/lib/connection-store";

const setupScopes: EffectScope[] = [];
afterEach(() => {
  for (const scope of setupScopes.splice(0)) scope.stop();
  clearCallState();
  clearMucCallParticipants();
  clearAllMucCallSessionCacheForTests();
  clearDmCallActivities();
  $callConnecting.set(false);
  $callMicEnabled.set(true);
  $callCamEnabled.set(true);
  $callUiMode.set("split");
  connectionStore.client = null;
  connectionStore.selfFullJid = null;
  connectionStore.session = null;
});

const liveKitJoin: LiveKitJoin = {
  url: "wss://livekit.example.test",
  room: "call-room",
  identity: "alice@example.com/web",
  token: "token",
};

/** The client of a shell whose server answers a call token refresh (#3721). */
function refreshingClient(fullJid: string) {
  const refresh_call_token = mock(async () => freshLiveKitJoinFor(fullJid));
  return { fullJid, xmpp: { refresh_call_token } };
}

function freshLiveKitJoinFor(identity: string): LiveKitJoin {
  return { ...liveKitJoinFor(identity), token: jwtWithExp(4_102_444_900) };
}

async function settled(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

function liveKitJoinFor(identity = "alice@example.com/web"): LiveKitJoin {
  return {
    url: "wss://livekit.example.test",
    room: "call-room",
    identity,
    token: jwtWithExp(4_102_444_800),
  };
}

function jwtWithExp(exp: number): string {
  return [
    base64Url(JSON.stringify({ alg: "none", typ: "JWT" })),
    base64Url(JSON.stringify({ exp })),
    "sig",
  ].join(".");
}

function base64Url(value: string): string {
  return btoa(value).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

describe("call activity dock model", () => {
  test("surfaces group calls and DM calls across sidebar modes", () => {
    const dmActivity: DmCallActivity = {
      peerJid: "bob@example.com",
      sid: "dm-call-1",
      media: { audio: true, video: true },
      state: "accepted",
      direction: "incoming",
      updatedAt: "2026-05-25T12:00:00.000Z",
    };

    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
        { id: "design", name: "Design", jid: "design@conference.example.com" },
      ],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
      ],
      activeChannelId: "general",
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["general@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 3,
      },
      callParticipants: {
        "general@conference.example.com": ["alice", "bob", "carol"],
      },
      dmCallActivities: {
        "bob@example.com": dmActivity,
      },
    });

    expect(entries).toEqual([
      {
        kind: "channel",
        key: "channel:general",
        channelId: "general",
        roomJid: "general@conference.example.com",
        title: "General",
        participantCount: 3,
        participantLabels: ["alice", "bob", "carol"],
        media: { audio: true, video: false },
        isKnownChannel: true,
        isActive: true,
      },
      {
        kind: "dm",
        key: "dm:bob@example.com:dm-call-1",
        peerJid: "bob@example.com",
        sid: "dm-call-1",
        title: "Bob",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
        isActive: false,
      },
    ]);
  });

  test("surfaces group-DM room calls while the DM sidebar is active", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      groupDms: [
        { id: "gdm-launch", name: "Launch crew", roomJid: "group-dm-launch@muc.example.com" },
      ],
      conversations: [],
      activeChannelId: "gdm-launch",
      activeChannelRoomJid: "group-dm-launch@muc.example.com",
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set(["group-dm-launch@muc.example.com"]),
      managedMucDomain: "muc.example.com",
      callParticipantCounts: {
        "group-dm-launch@muc.example.com": 2,
      },
      callParticipants: {
        "group-dm-launch@muc.example.com": ["alice", "bob"],
      },
      callMediaByRoom: {
        "group-dm-launch@muc.example.com": { audio: true, video: true },
      },
      dmCallActivities: {},
    });

    expect(entries).toEqual([
      {
        kind: "channel",
        key: "group-dm:gdm-launch",
        channelId: "gdm-launch",
        roomJid: "group-dm-launch@muc.example.com",
        title: "Launch crew",
        participantCount: 2,
        participantLabels: ["alice", "bob"],
        media: { audio: true, video: true },
        isKnownChannel: true,
        isActive: true,
        isGroupDm: true,
      },
    ]);
    expect(callActivityDockSelection(entries[0], { phase: "idle" }, "alice@example.com/web")).toEqual({
      kind: "group-dm-join",
      roomJid: "group-dm-launch@muc.example.com",
      media: { audio: true, video: true },
    });
    expect(callActivityDockSelection(entries[0], {
      phase: "outgoing",
      to: "bob@example.com",
      sid: "dm-call",
      media: { audio: true, video: false },
    }, "alice@example.com/web")).toEqual({
      kind: "group-dm",
      roomJid: "group-dm-launch@muc.example.com",
    });
  });

  test("falls back to peer localpart and orders DM calls by recency", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: "carol@example.com",
      sidebarMode: "dms",
      activeChannelJids: new Set(),
      callParticipantCounts: {},
      dmCallActivities: {
        "bob@example.com": {
          peerJid: "bob@example.com",
          sid: "older",
          media: { audio: true, video: false },
          state: "ringing",
          direction: "outgoing",
          updatedAt: "2026-05-25T11:00:00.000Z",
        },
        "carol@example.com": {
          peerJid: "carol@example.com",
          sid: "newer",
          media: { audio: true, video: false },
          state: "accepted",
          direction: "unknown",
          updatedAt: "2026-05-25T12:00:00.000Z",
        },
      },
    });

    expect(entries.map((entry) => entry.title)).toEqual(["carol", "bob"]);
    expect(entries[0]).toMatchObject({
      kind: "dm",
      peerJid: "carol@example.com",
      isActive: true,
    });
  });

  test("sorts active-call hub entries by user urgency after refresh", () => {
    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
        { peerJid: "carol@example.com", peerUsername: "Carol" },
        { peerJid: "dana@example.com", peerUsername: "Dana" },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 3,
      },
      dmCallActivities: {
        "bob@example.com": {
          peerJid: "bob@example.com",
          remoteFullJid: "bob@example.com/phone",
          sid: "incoming",
          media: { audio: true, video: false },
          state: "ringing",
          direction: "incoming",
          updatedAt: "2026-05-25T10:00:00.000Z",
        },
        "carol@example.com": {
          peerJid: "carol@example.com",
          remoteFullJid: "carol@example.com/phone",
          sid: "reconnect",
          media: { audio: true, video: true },
          join: liveKitJoinFor(),
          state: "accepted",
          direction: "incoming",
          updatedAt: "2026-05-25T12:00:00.000Z",
        },
        "dana@example.com": {
          peerJid: "dana@example.com",
          sid: "syncing",
          media: { audio: true, video: false },
          mediaKnown: false,
          state: "accepted",
          direction: "unknown",
          updatedAt: "2026-05-25T13:00:00.000Z",
        },
      },
    });

    const sorted = sortCallActivityDockEntries(entries, { phase: "idle" }, "alice@example.com/web");

    expect(sorted.map((entry) => entry.key)).toEqual([
      "dm:bob@example.com:incoming",
      "dm:carol@example.com:reconnect",
      "channel:general",
      "dm:dana@example.com:syncing",
    ]);
  });

  test("maps active rows to direct join, return, or reconnect actions", () => {
    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
        { peerJid: "carol@example.com", peerUsername: "Carol" },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 2,
      },
      dmCallActivities: {
        "bob@example.com": {
          peerJid: "bob@example.com",
          sid: "live",
          media: { audio: true, video: true },
          remoteFullJid: "bob@example.com/phone",
          join: liveKitJoinFor(),
          state: "accepted",
          direction: "incoming",
          updatedAt: "2026-05-25T12:00:00.000Z",
        },
        "carol@example.com": {
          peerJid: "carol@example.com",
          sid: "ring",
          media: { audio: true, video: false },
          state: "ringing",
          direction: "incoming",
          updatedAt: "2026-05-25T11:00:00.000Z",
        },
      },
    });

    expect(entries.map((entry) => callActivityDockSelection(entry, { phase: "idle" }, "alice@example.com/web"))).toEqual([
      {
        kind: "channel-join",
        channelId: "general",
        roomJid: "general@conference.example.com",
        media: { audio: true, video: false },
      },
      {
        kind: "dm-reconnect",
        peerJid: "bob@example.com",
        media: { audio: true, video: true },
      },
      {
        kind: "dm-open",
        peerJid: "carol@example.com",
      },
    ]);
    expect(callActivityDockAction(entries[0], {
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-call",
      media: { audio: true, video: false },
      join: { url: "wss://livekit.example.test", room: "general", identity: "alice", token: "token" },
    }, "alice@example.com/web")).toBe("return");
    expect(callActivityDockAction(entries[0], {
      phase: "muc-pending",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-call",
      media: { audio: true, video: false },
      selfNick: "alice",
      attemptId: "attempt-1",
    }, "alice@example.com/web")).toBe("return");
    expect(callActivityDockSelection(entries[0], {
      phase: "outgoing",
      to: "bob@example.com",
      sid: "dm-call",
      media: { audio: true, video: false },
    }, "alice@example.com/web")).toEqual({
      kind: "channel",
      channelId: "general",
      roomJid: "general@conference.example.com",
    });
    expect(callActivityDockAction(entries[1], {
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/desktop",
      sid: "live",
      media: { audio: true, video: true },
      join: { url: "wss://livekit.example.test", room: "dm", identity: "alice", token: "token" },
    }, "alice@example.com/web")).toBe("return");
    expect(callActivityDockSelection(entries[1], {
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/desktop",
      sid: "live",
      media: { audio: true, video: true },
      join: { url: "wss://livekit.example.test", room: "dm", identity: "alice", token: "token" },
    }, "alice@example.com/web")).toEqual({
      kind: "dm-open",
      peerJid: "bob@example.com",
    });
    expect(callActivityDockAction(entries[1], {
      phase: "outgoing",
      to: "dana@example.com",
      sid: "other-call",
      media: { audio: true, video: false },
    }, "alice@example.com/web")).toBe("open");
  });

  test("maps advertised Muji video media into group-call join selections", () => {
    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 2,
      },
      callMediaByRoom: {
        "general@conference.example.com": { audio: true, video: true },
      },
      dmCallActivities: {},
    });

    expect(entries[0]).toMatchObject({
      kind: "channel",
      media: { audio: true, video: true },
    });
    expect(callActivityDockSelection(entries[0], { phase: "idle" }, "alice@example.com/web")).toEqual({
      kind: "channel-join",
      channelId: "general",
      roomJid: "general@conference.example.com",
      media: { audio: true, video: true },
    });
  });

  test("surfaces group calls while the channel directory is still loading", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 2,
      },
      dmCallActivities: {},
    });

    expect(entries).toEqual([
      {
        kind: "channel",
        key: "channel:general@conference.example.com",
        channelId: null,
        roomJid: "general@conference.example.com",
        title: "general",
        participantCount: 2,
        participantLabels: [],
        media: { audio: true, video: false },
        isKnownChannel: false,
        isActive: false,
      },
    ]);
  });

  test("resolves id-only known channels through the managed MUC domain", () => {
    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General" },
      ],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["general@custom-muc.example.test"]),
      managedMucDomain: "custom-muc.example.test",
      callParticipantCounts: {
        "general@custom-muc.example.test": 3,
      },
      dmCallActivities: {},
    });

    expect(entries).toEqual([
      {
        kind: "channel",
        key: "channel:general",
        channelId: "general",
        roomJid: "general@custom-muc.example.test",
        title: "General",
        participantCount: 3,
        participantLabels: [],
        media: { audio: true, video: false },
        isKnownChannel: true,
        isActive: false,
      },
    ]);
  });

  test("resolves known-channel room JIDs from normalized call count keys", () => {
    const entries = buildCallActivityDockEntries({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "General@Conference.Example.com/alice": 2,
      },
      dmCallActivities: {},
    });

    expect(entries).toEqual([
      {
        kind: "channel",
        key: "channel:general",
        channelId: "general",
        roomJid: "general@conference.example.com",
        title: "General",
        participantCount: 2,
        participantLabels: [],
        media: { audio: true, video: false },
        isKnownChannel: true,
        isActive: false,
      },
    ]);
  });

  test("filters fallback group calls to the managed MUC domain", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 2,
        "general@other-muc.example.com": 4,
      },
      dmCallActivities: {},
    });

    expect(entries).toHaveLength(1);
    expect(entries[0]).toMatchObject({
      kind: "channel",
      roomJid: "general@conference.example.com",
      participantCount: 2,
      isKnownChannel: false,
    });
  });

  test("does not surface unmatched fallback group calls without a trusted MUC domain", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      callParticipantCounts: {
        "general@conference.example.com": 2,
      },
      dmCallActivities: {},
    });

    expect(entries).toEqual([]);
  });

  test("marks fallback group call active by room JID instead of an inferred channel ID", () => {
    const entries = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: "channel-uuid",
      activeChannelRoomJid: "general@conference.example.com",
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {
        "general@conference.example.com": 2,
      },
      dmCallActivities: {},
    });

    expect(entries[0]).toMatchObject({
      kind: "channel",
      channelId: null,
      roomJid: "general@conference.example.com",
      isActive: true,
    });
  });
});

describe("CallActivityDock rendering", () => {
  test("renders group and DM call entries from the live stores", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-call-1",
        media: { audio: true, video: true },
        remoteFullJid: "bob@example.com/phone",
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderCallActivityDock({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob", unreadCount: 0 },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set<string>(),
      selfFullJid: "alice@example.com/web",
    });

    expect(html).toContain("Live huddles and calls");
    expect(html).toContain("General");
    expect(html).toContain("Bob");
    expect(html).toContain("Huddle");
    expect(html).toContain("Video call");
    expect(html).toContain("2 people");
    expect(html).toContain("alice, bob");
    expect(html).toContain("Live");
    expect(html).toContain("Join");
    expect(html).toContain("Reconnect");
    expect(html).toContain('aria-label="Join General, Huddle · 2 people, alice, bob in the huddle"');
    expect(html).toContain('aria-label="Reconnect Bob, Video call · Live"');
    expect(html).toContain('aria-label="Hang up Bob video call"');
  });

  test("renders discovered group video calls with video join media", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });
    $mucCallMedia.set({
      "general@conference.example.com": { audio: true, video: true },
    });

    const html = await renderCallActivityDock({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["general@conference.example.com"]),
      managedMucDomain: "conference.example.com",
    });

    expect(html).toContain("Video huddle");
    expect(html).toContain('aria-label="Join General, Video huddle · 2 people, alice, bob in the huddle"');
  });

  test("lets the activity dock leave a retained local group call after refresh", async () => {
    connectionStore.session = {
      username: "alice",
      jid: "alice@example.com",
    } as typeof connectionStore.session;
    connectionStore.client = {
      fullJid: "alice@example.com/web",
    } as unknown as typeof connectionStore.client;
    applyMucCallPresence({
      from: "general@conference.example.com/alice",
      muc_jid: "alice@example.com/web",
      muji: { preparing: false, active: true },
    });
    applyMucCallPresence({
      from: "general@conference.example.com/bob",
      muc_jid: "bob@example.com/phone",
      muji: { preparing: false, active: true },
    });
    const props = {
      channels: [{ id: "general", name: "General", jid: "general@conference.example.com" }],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["general@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      selfFullJid: "alice@example.com/web",
    };

    const html = await renderCallActivityDock(props);
    expect(html).toContain('aria-label="Leave General huddle"');
    expect(html).toContain("Rejoin");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CallActivityDock.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "endEntry")({
      kind: "channel",
      key: "channel:general",
      channelId: "general",
      roomJid: "general@conference.example.com",
      title: "General",
      participantCount: 2,
      participantLabels: ["alice", "bob"],
      media: { audio: true, video: false },
      isKnownChannel: true,
      isActive: false,
    });

    expect(emitted).toEqual([
      ["leaveChannelCall", "general@conference.example.com"],
    ]);
  });

  test("activates group-DM call rows through DM-specific join and open events", async () => {
    const props = {
      channels: [],
      groupDms: [
        { id: "gdm-launch", name: "Launch crew", roomJid: "group-dm-launch@muc.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set(["group-dm-launch@muc.example.com"]),
      managedMucDomain: "muc.example.com",
      callParticipants: {
        "group-dm-launch@muc.example.com": ["alice", "bob"],
      },
      callMediaByRoom: {
        "group-dm-launch@muc.example.com": { audio: true, video: true },
      },
      selfFullJid: "alice@example.com/web",
    };

    const emitted: unknown[][] = [];
    let bindings = await setupVueComponent("../src/components/calls/CallActivityDock.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "selectEntry")(
      setupBindingRefValue<unknown[]>(bindings, "visibleEntries")[0],
    );

    expect(emitted).toEqual([
      ["joinGroupDmCall", "group-dm-launch@muc.example.com", { audio: true, video: true }],
    ]);

    clearCallState();
    $callState.set({
      phase: "outgoing",
      to: "bob@example.com",
      sid: "dm-call",
      media: { audio: true, video: false },
    });
    emitted.length = 0;
    bindings = await setupVueComponent("../src/components/calls/CallActivityDock.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "selectEntry")(
      setupBindingRefValue<unknown[]>(bindings, "visibleEntries")[0],
    );

    expect(emitted).toEqual([
      ["selectGroupDm", "group-dm-launch@muc.example.com"],
    ]);
  });

  test("renders active group calls before channel metadata hydrates", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });

    const html = await renderCallActivityDock({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set<string>(),
      managedMucDomain: "conference.example.com",
    });

    expect(html).toContain("Live huddles and calls");
    expect(html).toContain("general");
    expect(html).toContain("Huddle · syncing");
    expect(html).toContain("2 people");
    expect(html).toContain("alice, bob");
    expect(html).toContain("Join");
    expect(html).toContain("aria-label=\"Join general, Huddle · syncing · 2 people, alice, bob in the huddle\"");
    expect(html).not.toContain("disabled");
  });

  test("routes pre-hydration group-DM fallback calls through DM-specific events", async () => {
    const props = {
      channels: [],
      groupDms: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
      managedMucDomain: "muc.example.com",
      callParticipants: {
        "group-dm-launch@muc.example.com": ["alice", "bob"],
      },
      callMediaByRoom: {
        "group-dm-launch@muc.example.com": { audio: true, video: true },
      },
      selfFullJid: "alice@example.com/web",
    };

    const entries = buildCallActivityDockEntries({
      ...props,
      callParticipantCounts: {
        "group-dm-launch@muc.example.com": 2,
      },
      dmCallActivities: {},
    });
    expect(callActivityDockSelection(entries[0], { phase: "idle" }, "alice@example.com/web")).toEqual({
      kind: "group-dm-join",
      roomJid: "group-dm-launch@muc.example.com",
      media: { audio: true, video: true },
    });

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CallActivityDock.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "selectEntry")(
      setupBindingRefValue<unknown[]>(bindings, "visibleEntries")[0],
    );

    expect(emitted).toEqual([
      ["joinGroupDmCall", "group-dm-launch@muc.example.com", { audio: true, video: true }],
    ]);
  });

  test("keeps unmatched channel fallback calls on channel events while DMs are open", async () => {
    const props = {
      channels: [],
      groupDms: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
      managedMucDomain: "muc.example.com",
      callParticipants: {
        "general@muc.example.com": ["alice", "bob"],
      },
      selfFullJid: "alice@example.com/web",
    };

    const entries = buildCallActivityDockEntries({
      ...props,
      callParticipantCounts: {
        "general@muc.example.com": 2,
      },
      dmCallActivities: {},
    });
    expect(callActivityDockSelection(entries[0], { phase: "idle" }, "alice@example.com/web")).toEqual({
      kind: "channel-join",
      channelId: null,
      roomJid: "general@muc.example.com",
      media: { audio: true, video: false },
    });

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CallActivityDock.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "selectEntry")(
      setupBindingRefValue<unknown[]>(bindings, "visibleEntries")[0],
    );

    expect(emitted).toEqual([
      ["joinChannelCall", null, "general@muc.example.com", { audio: true, video: false }],
    ]);
  });

  test("keeps group calls visible when the desktop DM dock suppresses DM rows", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob", "carol"],
    });
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-call-1",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderCallActivityDock({
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob", unreadCount: 0 },
      ],
      activeChannelId: null,
      activePeerJid: "bob@example.com",
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
      showDmCalls: false,
    });

    expect(html).toContain("General");
    expect(html).toContain("alice, bob +1");
    expect(html).toContain('aria-label="Join General, Huddle · 3 people, alice, bob +1 in the huddle"');
    expect(html).not.toContain("Bob");
    expect(html).not.toContain("Video call");
  });

  test("renders incoming 1:1 call activity without a false answer affordance", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-call-1",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderCallActivityDock({
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob", unreadCount: 0 },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
    });

    expect(html).toContain("Bob");
    expect(html).toContain("Voice call");
    expect(html).toContain("Ringing");
    expect(html).toContain("Open");
    expect(html).not.toContain("Answer");
  });

  test("renders hydrated incoming 1:1 calls as answer affordances when the proposer full JID is known", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-call-1",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderCallActivityDock({
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob", unreadCount: 0 },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
    });

    expect(html).toContain("Bob");
    expect(html).toContain("Voice call");
    expect(html).toContain("Ringing");
    expect(html).toContain("Answer");
    expect(html).toContain('aria-label="Answer Bob, Voice call · Ringing"');
  });

  test("renders a conversation group call banner and emits join", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });

    const props = {
      roomJid: "general@conference.example.com",
      channelId: "general",
      channelName: "General",
      dmPeerJid: null,
      dmPeerName: null,
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain('role="region"');
    expect(html).toContain('aria-label="General has a live huddle"');
    expect(html).toContain("General has a live huddle");
    expect(html).toContain("Live now");
    expect(html).toContain("Voice huddle");
    expect(html).toContain("Room");
    expect(html).toContain("2 people connected in this room.");
    expect(html).toContain("Join");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();

    expect(emitted).toEqual([
      ["joinChannelCall", "general", "general@conference.example.com", { audio: true, video: false }],
    ]);
  });

  test("hides the conversation group banner while this resource is already in that call", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });
    $callState.set({
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-live",
      media: { audio: true, video: false },
      join: liveKitJoin,
    });

    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", {
      roomJid: "general@conference.example.com",
      channelId: "general",
      channelName: "General",
      dmPeerJid: null,
      dmPeerName: null,
    });

    expect(html).not.toContain("General has a live huddle");
  });

  test("lets a hard-refreshed tab leave its own retained group-call presence", async () => {
    connectionStore.session = {
      username: "alice",
      jid: "alice@example.com",
    } as typeof connectionStore.session;
    connectionStore.client = {
      fullJid: "alice@example.com/web",
    } as unknown as typeof connectionStore.client;
    applyMucCallPresence({
      from: "general@conference.example.com/alice",
      muc_jid: "alice@example.com/web",
      muji: { preparing: false, active: true },
    });
    applyMucCallPresence({
      from: "general@conference.example.com/bob",
      muc_jid: "bob@example.com/phone",
      muji: { preparing: false, active: true },
    });

    const props = {
      roomJid: "general@conference.example.com",
      channelId: "general",
      channelName: "General",
      dmPeerJid: null,
      dmPeerName: null,
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain("Recovered after refresh");
    expect(html).toContain("This browser is still listed in the huddle after reload.");
    expect(html).toContain("Rejoin");
    expect(html).toContain("Leave");
    expect(html).toContain('aria-label="Leave General huddle after refresh"');

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();
    setupBindingFunction(bindings, "activateSecondaryBanner")();

    expect(emitted).toEqual([
      ["joinChannelCall", "general", "general@conference.example.com", { audio: true, video: false }],
      ["leaveChannelCall", "general@conference.example.com"],
    ]);
  });

  test("conversation group banner rejoins advertised video calls as video", async () => {
    applyMucCallPresence({
      from: "general@conference.example.com/alice",
      muc_jid: "alice@example.com/web",
      muji: { preparing: false, active: true, audio: true, video: true },
    });
    const props = {
      roomJid: "general@conference.example.com",
      channelId: "general",
      channelName: "General",
      dmPeerJid: null,
      dmPeerName: null,
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain("Video huddle");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();

    expect(emitted).toEqual([
      ["joinChannelCall", "general", "general@conference.example.com", { audio: true, video: true }],
    ]);
  });

  test("keeps the conversation call live region mounted before call activity arrives", async () => {
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", {
      roomJid: "general@conference.example.com",
      channelId: "general",
      channelName: "General",
      dmPeerJid: null,
      dmPeerName: null,
    });

    expect(html).toContain('aria-live="polite"');
    expect(html).toContain('aria-atomic="true"');
    expect(html).not.toContain('role="region"');
    expect(html).not.toContain('aria-label="Conversation call status"');
    expect(html).not.toContain("Join");
    expect(html).not.toContain("General has a live huddle");
  });

  test("renders a conversation DM accepted-call banner and emits reconnect", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-live",
        media: { audio: true, video: true },
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const props = {
      roomJid: null,
      channelId: null,
      channelName: null,
      dmPeerJid: "bob@example.com",
      dmPeerName: "Bob",
      selfFullJid: "alice@example.com/web",
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain("Call with Bob is live");
    expect(html).toContain("Recovered after refresh");
    expect(html).toContain("Video call");
    expect(html).toContain("1:1");
    expect(html).toContain("The video call is still live after reload.");
    expect(html).toContain("Rejoin");
    expect(html).toContain("Hang up");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();
    setupBindingFunction(bindings, "activateSecondaryBanner")();

    expect(emitted).toEqual([
      ["reconnectDm", "bob@example.com", { audio: true, video: true }],
      ["endDm", "bob@example.com", "dm-live"],
    ]);
  });

  test("renders a conversation DM incoming-call banner and emits answer", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-ring",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const props = {
      roomJid: null,
      channelId: null,
      channelName: null,
      dmPeerJid: "bob@example.com",
      dmPeerName: "Bob",
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain("Incoming call");
    expect(html).toContain("Voice call");
    expect(html).toContain("Ringing");
    expect(html).toContain("Bob is calling");
    expect(html).toContain("Bob is calling with a voice call.");
    expect(html).toContain("Answer");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();

    expect(emitted).toEqual([
      ["answerDm", "bob@example.com", "bob@example.com/phone", "dm-ring", { audio: true, video: false }],
    ]);
  });

  test("keeps unavailable conversation DM banners passive", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        sid: "dm-live",
        media: { audio: true, video: false },
        mediaKnown: false,
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const props = {
      roomJid: null,
      channelId: null,
      channelName: null,
      dmPeerJid: "bob@example.com",
      dmPeerName: "Bob",
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);
    expect(html).toContain("Call with Bob is live");
    expect(html).toContain("Syncing");
    expect(html).toContain("Details pending");
    expect(html).toContain("Reconnect details are not available on this tab yet.");
    expect(html).toContain("Unavailable");
    expect(html).toContain("disabled");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();
    expect(emitted).toEqual([]);
  });

  test("labels accepted DM calls that belong to another resource as unavailable here", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-live-other-resource",
        media: { audio: true, video: false },
        join: liveKitJoinFor("alice@example.com/phone"),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", {
      roomJid: null,
      channelId: null,
      channelName: null,
      dmPeerJid: "bob@example.com",
      dmPeerName: "Bob",
      selfFullJid: "alice@example.com/web",
    });

    expect(html).toContain("Other device");
    expect(html).toContain("This call is live on another browser or device.");
    expect(html).toContain("Unavailable");
    expect(html).not.toContain("Waiting for call details to finish syncing.");
  });

  test("lets expired same-resource conversation DM banners still end the call", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-live-expired",
        media: { audio: true, video: true },
        join: {
          ...liveKitJoinFor("alice@example.com/web"),
          token: jwtWithExp(Math.floor(Date.now() / 1000) + 10),
        },
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const props = {
      roomJid: null,
      channelId: null,
      channelName: null,
      dmPeerJid: "bob@example.com",
      dmPeerName: "Bob",
      selfFullJid: "alice@example.com/web",
    };
    const html = await renderVueComponent("../src/components/calls/ConversationCallBanner.vue", props);

    expect(html).toContain("Recovered after refresh");
    expect(html).toContain("The saved reconnect details for this video call expired, but this tab can still hang up.");
    expect(html).toContain("Unavailable");
    expect(html).toContain("Hang up");
    expect(html).not.toContain("Rejoin");

    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/ConversationCallBanner.vue", props, (...args) => {
      emitted.push(args);
    });
    setupBindingFunction(bindings, "activateBanner")();
    setupBindingFunction(bindings, "activateSecondaryBanner")();
    expect(emitted).toEqual([
      ["endDm", "bob@example.com", "dm-live-expired"],
    ]);
  });

  test("suppresses header DM activity controls when the conversation banner owns them", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com/phone",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-ring",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const html = await renderVueComponent("../src/components/calls/CallButton.vue", {
      peerBareJid: "bob@example.com",
    });

    expect(html).not.toContain("Answer voice call");
    expect(html).not.toContain("Incoming voice call");
    expect(html).not.toContain("Start voice call");
  });

  test("suppresses header MUC start controls when the conversation banner owns the live call", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });

    const html = await renderVueComponent("../src/components/calls/MucCallButton.vue", {
      roomJid: "general@conference.example.com",
    });

    expect(html).not.toContain("Start a voice huddle");
    expect(html).not.toContain("Start a video huddle");
  });

  test("is mounted in the desktop context column and visible mobile shell", () => {
    const readyShell = readFileSync(new URL("../src/components/chat/ChatReadyShell.vue", import.meta.url), "utf8");
    const mobileDrawers = readFileSync(new URL("../src/components/chat/ChatMobileDrawers.vue", import.meta.url), "utf8");
    const roomsPage = readFileSync(new URL("../src/components/community/pages/RoomsPage.vue", import.meta.url), "utf8");
    const callActivityDock = readFileSync(new URL("../src/components/calls/CallActivityDock.vue", import.meta.url), "utf8");
    const contentArea = readFileSync(new URL("../src/components/chat/ContentArea.vue", import.meta.url), "utf8");
    const callButton = readFileSync(new URL("../src/components/calls/CallButton.vue", import.meta.url), "utf8");
    const mucCallButton = readFileSync(new URL("../src/components/calls/MucCallButton.vue", import.meta.url), "utf8");
    const callStart = readFileSync(new URL("../src/lib/calls/use-call-start.ts", import.meta.url), "utf8");
    const conversationBanner = readFileSync(new URL("../src/components/calls/ConversationCallBanner.vue", import.meta.url), "utf8");

    expect(mucCallButton).toContain("useMucCallStart");
    // A rejoin takes the full join for a fresh token, never a cached one (#2534).
    expect(callStart).not.toContain("tryResumeFirst");
    expect(readyShell).not.toContain("tryResumeFirst");

    expect(readyShell).toContain("import CallActivityDock");
    expect(readyShell).toContain("import CurrentCallPanel");
    expect(readyShell.match(/<CallActivityDock/g)?.length ?? 0).toBeGreaterThanOrEqual(2);
    expect(readyShell.match(/<CurrentCallPanel/g)?.length ?? 0).toBeGreaterThanOrEqual(2);
    expect(readyShell).toContain("class=\"current-call-panel--mobile\"");
    expect(readyShell).toContain("class=\"call-activity-dock--mobile\"");
    expect(readyShell).toContain(":join-channel-call=\"joinChannelCallFromActivity\"");
    expect(readyShell).toContain(":call-participants=\"retainedMucCallParticipantsStore\"");
    expect(readyShell).toContain(":call-media-by-room=\"retainedMucCallMediaStore\"");
    expect(readyShell).toContain("@select-channel=\"onSelectChannelFromSidebar\"");
    expect(readyShell).toContain("@select-group-dm=\"selectGroupDm\"");
    expect(readyShell).toContain("@join-channel-call=\"joinChannelCallFromActivity\"");
    expect(readyShell).toContain("@join-group-dm-call=\"joinGroupDmCallFromActivity\"");
    expect(readyShell.match(/@leave-channel-call="leaveRetainedChannelCall"/g)?.length ?? 0).toBeGreaterThanOrEqual(2);
    expect(readyShell).toContain("@answer-dm=\"answerDmFromActivity\"");
    expect(readyShell).toContain("@select-dm=\"selectDm\"");
    expect(readyShell).toContain("@reconnect-dm=\"reconnectDmFromDock\"");
    expect(readyShell).toContain("@end-dm=\"endRecoveredDmFromActivity\"");

    expect(mobileDrawers).not.toContain("CallActivityDock");
    // Browse rooms joins a live huddle through the shell handler.
    expect(roomsPage).toContain("props.joinChannelCall?.(");
    expect(readyShell).toContain(":call-participants=\"retainedMucCallParticipantsStore\"");
    // The dock always leaves out the open conversation and your own call.
    expect(callActivityDock).not.toContain("hideCurrentCall");
    expect(callActivityDock).toContain("!entry.isActive && !isCurrentCallEntry(entry)");
    expect(callActivityDock).toContain("entry.peerJid.toLowerCase() === barePeerJid(peer).toLowerCase()");

    expect(contentArea).toContain("import ConversationCallBanner");
    expect(contentArea).toContain("<ConversationCallBanner");
    expect(contentArea).toContain("@join-channel-call=\"(channelId, roomJid, media) => emit('joinChannelCall', channelId, roomJid, media)\"");
    expect(contentArea).toContain("@leave-channel-call=\"(roomJid) => emit('leaveChannelCall', roomJid)\"");
    expect(contentArea).toContain("@answer-dm=\"(peerJid, remoteFullJid, sid, media) => emit('answerDm', peerJid, remoteFullJid, sid, media)\"");
    expect(contentArea).toContain("@reconnect-dm=\"(peerJid, media) => emit('reconnectDm', peerJid, media)\"");
    expect(contentArea).toContain("@end-dm=\"(peerJid, sid) => emit('endDm', peerJid, sid)\"");
    expect(readyShell).toContain("@join-channel-call=\"joinChannelCallFromActivity\"");
    expect(readyShell).toContain("@leave-channel-call=\"leaveRetainedChannelCall\"");
    expect(readyShell).toContain("@answer-dm=\"answerDmFromActivity\"");
    expect(readyShell).toContain("@reconnect-dm=\"reconnectDmFromDock\"");
    expect(readyShell).toContain("@end-dm=\"endRecoveredDmFromActivity\"");
    // The header buttons only start a huddle or call; the banner owns the rest.
    expect(callButton).not.toContain("showActivityControls");
    expect(callButton).toContain("v-if=\"showStartControls\"");
    expect(mucCallButton).not.toContain("CallActivePill");
    expect(mucCallButton).toContain("useMucCallStart(() => props.roomJid)");
    expect(callStart).toContain("const roomCall = useRoomHasActiveCall(roomJid)");
    expect(callStart).toContain("!roomCall.hasActiveCall.value");
    expect(conversationBanner).toContain("canEndRecoveredDmCallActivity");
    expect(conversationBanner).not.toContain("function isBusy");
  });

  test("ContentArea forwards conversation call banner events at runtime", async () => {
    const emitted: unknown[][] = [];
    const previousProbe = (globalThis as {
      __waddleConversationCallBannerProbe?: (
        props: Record<string, unknown>,
        emit: (event: string, ...args: unknown[]) => void,
      ) => void;
    }).__waddleConversationCallBannerProbe;
    const media = { audio: true, video: false };
    (globalThis as {
      __waddleConversationCallBannerProbe?: (
        props: Record<string, unknown>,
        emit: (event: string, ...args: unknown[]) => void,
      ) => void;
    }).__waddleConversationCallBannerProbe = (props, emit) => {
      expect(props.roomJid).toBe("general@conference.example.com");
      expect(props.channelId).toBe("general");
      expect(props.dmPeerJid).toBe("bob@example.com");
      emit("joinChannelCall", "general", "general@conference.example.com", media);
      emit("leaveChannelCall", "general@conference.example.com");
      emit("answerDm", "bob@example.com", "bob@example.com/phone", "sid-1", media);
      emit("reconnectDm", "bob@example.com", media);
      emit("endDm", "bob@example.com", "sid-2");
    };

    try {
      await suppressVueLifecycleSetupWarnings(() => renderVueComponent("../src/components/chat/ContentArea.vue", {
        ...contentAreaBaseProps(),
        onJoinChannelCall: (...args: unknown[]) => emitted.push(["joinChannelCall", ...args]),
        onLeaveChannelCall: (...args: unknown[]) => emitted.push(["leaveChannelCall", ...args]),
        onAnswerDm: (...args: unknown[]) => emitted.push(["answerDm", ...args]),
        onReconnectDm: (...args: unknown[]) => emitted.push(["reconnectDm", ...args]),
        onEndDm: (...args: unknown[]) => emitted.push(["endDm", ...args]),
      }));
    } finally {
      (globalThis as {
        __waddleConversationCallBannerProbe?: (
          props: Record<string, unknown>,
          emit: (event: string, ...args: unknown[]) => void,
        ) => void;
      }).__waddleConversationCallBannerProbe = previousProbe;
    }

    expect(emitted).toEqual([
      ["joinChannelCall", "general", "general@conference.example.com", media],
      ["leaveChannelCall", "general@conference.example.com"],
      ["answerDm", "bob@example.com", "bob@example.com/phone", "sid-1", media],
      ["reconnectDm", "bob@example.com", media],
      ["endDm", "bob@example.com", "sid-2"],
    ]);
  });

  test("renders the persistent current-call panel for an active DM call", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: false },
      join: liveKitJoin,
    });
    $callMicEnabled.set(false);

    const html = await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
      ],
      activeChannelId: null,
      activeChannelRoomJid: null,
      activePeerJid: null,
    });

    expect(html).toContain('aria-label="Current call"');
    expect(html).toContain("Bob");
    expect(html).toContain("Connected");
    expect(html).toContain("Voice call");
    expect(html).toContain("1:1");
    expect(html).toContain("Return");
    expect(html).toContain('aria-label="Unmute microphone"');
    expect(html).not.toContain("aria-pressed");
    expect(html).toContain('aria-label="Hang up current call"');
  });

  test("renders the persistent current-call panel for a connecting group call", async () => {
    $callState.set({
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-live",
      media: { audio: true, video: true },
      join: liveKitJoin,
      selfNick: "alice",
    });
    $callConnecting.set(true);
    $mucCallParticipants.set({
      "general@conference.example.com": ["alice", "bob"],
    });

    const html = await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: "general",
      activeChannelRoomJid: "general@conference.example.com",
      activePeerJid: null,
    });

    expect(html).toContain("General");
    expect(html).toContain("Connecting...");
    expect(html).toContain("Huddle");
    expect(html).toContain("alice, bob");
    expect(html).toContain("Viewing");
    expect(html).toContain('aria-label="Viewing General huddle"');
    expect(html).toContain("disabled");
  });

  test("renders the local group-call nick before Muji participant replay reaches the current panel", async () => {
    $callState.set({
      phase: "muc-pending",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-live",
      media: { audio: true, video: false },
      selfNick: "alice",
      attemptId: "attempt-1",
    });

    const html = await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activeChannelRoomJid: null,
      activePeerJid: null,
    });

    expect(html).toContain("Starting huddle");
    expect(html).toContain("Huddle");
    expect(html).toContain("alice");
    expect(html).not.toContain("Group</span>");
  });

  test("routes the persistent current-call panel back to the owning conversation", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: false },
      join: liveKitJoin,
    });
    $callUiMode.set("expanded");
    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
      ],
      activeChannelId: null,
      activeChannelRoomJid: null,
      activePeerJid: null,
    }, (...args) => {
      emitted.push(args);
    });

    setupBindingFunction(bindings, "returnToCall")();

    expect(emitted).toEqual([["selectDm", "bob@example.com"]]);
    expect($callUiMode.get()).toBe("split");
  });

  test("keeps the viewing chip passive when already on the current call", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: false },
      join: liveKitJoin,
    });
    $callUiMode.set("expanded");
    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
      ],
      activeChannelId: null,
      activeChannelRoomJid: null,
      activePeerJid: "bob@example.com",
    }, (...args) => {
      emitted.push(args);
    });

    setupBindingFunction(bindings, "returnToCall")();

    expect(emitted).toEqual([]);
    expect($callUiMode.get()).toBe("expanded");
  });

  test("hides the current-call panel while the call's own stage is on screen", async () => {
    const dmProps = {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activeChannelRoomJid: null,
    };
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: false },
      join: liveKitJoin,
    });
    const panel = 'aria-label="Current call"';
    expect(await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      ...dmProps,
      activePeerJid: "bob@example.com",
    })).not.toContain(panel);
    expect(await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      ...dmProps,
      activePeerJid: null,
    })).toContain(panel);

    // A group call's stage only mounts once our nick is in the Muji list.
    const roomProps = {
      channels: [{ id: "general", name: "General", jid: "general@conference.example.com" }],
      conversations: [],
      activeChannelId: "general",
      activeChannelRoomJid: "general@conference.example.com",
      activePeerJid: null,
    };
    $callState.set({
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-live",
      media: { audio: true, video: true },
      join: liveKitJoin,
      selfNick: "alice",
    });
    connectionStore.session = { username: "alice" } as typeof connectionStore.session;
    $mucCallParticipants.set({ "general@conference.example.com": ["bob"] });
    const huddlePanel = 'aria-label="Current huddle"';
    expect(await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", roomProps)).toContain(huddlePanel);
    $mucCallParticipants.set({ "general@conference.example.com": ["alice", "bob"] });
    expect(await renderVueComponent("../src/components/calls/CurrentCallPanel.vue", roomProps)).not.toContain(huddlePanel);
  });

  test("filters the current local call out of rediscovery lists", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: true },
      join: liveKitJoin,
    });
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-live",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
      "carol@example.com": {
        peerJid: "carol@example.com",
        sid: "dm-other",
        media: { audio: true, video: false },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:02:00.000Z",
      },
    });

    const dockHtml = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [
        { peerJid: "bob@example.com", peerUsername: "Bob" },
        { peerJid: "carol@example.com", peerUsername: "Carol" },
      ],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
    });

    expect(dockHtml).toContain("Carol");
    expect(dockHtml).not.toContain("Bob");
  });

  test("leaves out the open conversation's huddle and a call that is still ringing here", async () => {
    $mucCallParticipants.set({
      "general@conference.example.com": ["bob"],
      "random@conference.example.com": ["carol"],
    });
    $callState.set({ phase: "incoming", from: "bob@example.com/phone", sid: "dm-ring", media: { audio: true, video: false } });
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-ring",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const html = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
        { id: "random", name: "Random", jid: "random@conference.example.com" },
      ],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: "general",
      activeChannelRoomJid: "general@conference.example.com",
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["general@conference.example.com", "random@conference.example.com"]),
      managedMucDomain: "conference.example.com",
    });

    expect(html).toContain("Random");
    expect(html).not.toContain("General");
    expect(html).not.toContain("Bob");
  });

  test("keeps different same-peer recovered call SIDs visible while the current call is hidden", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-current",
      media: { audio: true, video: true },
      join: liveKitJoinFor("alice@example.com/web"),
    });
    $dmCallActivities.set({
      "bob@example.com\u0000dm-current\u0000alice@example.com/web": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-current",
        media: { audio: true, video: true },
        join: liveKitJoinFor("alice@example.com/web"),
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
      "bob@example.com\u0000dm-orphan\u0000alice@example.com/web": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/laptop",
        sid: "dm-orphan",
        media: { audio: true, video: false },
        join: liveKitJoinFor("alice@example.com/web"),
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:02:00.000Z",
      },
    });

    const dockHtml = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
      selfFullJid: "alice@example.com/web",
    });

    expect(dockHtml).toContain("Bob");
    expect(dockHtml).toContain("Voice call · Live");
    expect(dockHtml).toContain('aria-label="Hang up Bob voice call"');
  });

  test("announces no other calls when the current call is filtered out", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: true },
      join: liveKitJoin,
    });
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-live",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const html = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
    });

    expect(html).toContain("No other live huddles or calls.");
    expect(html).not.toContain('aria-label="Live huddles and calls"');
  });

  test("announces no other calls while the current call has not echoed into activity yet", async () => {
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: true },
      join: liveKitJoinFor(),
    });

    const html = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "dms",
      activeChannelJids: new Set<string>(),
    });

    expect(html).toContain("No other live huddles or calls.");
    expect(html).not.toContain("No live huddles or calls.");
    expect(html).not.toContain('aria-label="Live huddles and calls"');
  });

  test("labels non-resumable accepted DM calls truthfully in the activity dock", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-other-device",
        media: { audio: true, video: true },
        join: liveKitJoinFor("alice@example.com/phone"),
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const html = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set<string>(),
      selfFullJid: "alice@example.com/web",
    });

    expect(html).toContain("Video call · Other device");
    expect(html).toContain('aria-label="Open Bob, Video call · Other device"');
    expect(html).not.toContain("Video call · Live");
  });

  test("keeps expired same-resource DM calls endable in the dock", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-expired",
        media: { audio: true, video: true },
        join: {
          ...liveKitJoinFor("alice@example.com/web"),
          token: jwtWithExp(Math.floor(Date.now() / 1000) + 10),
        },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });

    const html = await renderVueComponent("../src/components/calls/CallActivityDock.vue", {
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set<string>(),
      selfFullJid: "alice@example.com/web",
    });

    expect(html).toContain("Video call · Can hang up");
    expect(html).toContain('aria-label="Open Bob, Video call · Can hang up"');
    expect(html).toContain('aria-label="Hang up Bob video call"');
    expect(html).not.toContain("Reconnect Bob");
  });

  test("expands the persistent current-call panel into a known group channel", async () => {
    $callState.set({
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-live",
      media: { audio: true, video: true },
      join: liveKitJoin,
      selfNick: "alice",
    });
    const emitted: unknown[][] = [];
    const bindings = await setupVueComponent("../src/components/calls/CurrentCallPanel.vue", {
      channels: [
        { id: "general", name: "General", jid: "general@conference.example.com" },
      ],
      conversations: [],
      activeChannelId: null,
      activeChannelRoomJid: null,
      activePeerJid: null,
    }, (...args) => {
      emitted.push(args);
    });

    setupBindingFunction(bindings, "expandCall")();

    expect(emitted).toEqual([["selectChannel", "general", "general@conference.example.com"]]);
    expect($callUiMode.get()).toBe("expanded");
  });

  test("counts local current calls in the rail before discovery echoes activity", () => {
    expect(activeChannelRailCallCount({}, {
      phase: "muc-pending",
      kind: "muc",
      peer: "General@Conference.Example.com/alice",
      sid: "muc-call",
      media: { audio: true, video: false },
      selfNick: "alice",
      attemptId: "attempt-1",
    })).toBe(1);
    expect(activeChannelRailCallCount({
      "general@conference.example.com": 2,
    }, {
      phase: "active",
      kind: "muc",
      peer: "general@conference.example.com",
      sid: "muc-call",
      media: { audio: true, video: false },
      join: liveKitJoin,
      selfNick: "alice",
    })).toBe(1);
    expect(activeDmRailCallCount({}, {
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-call",
      media: { audio: true, video: true },
      join: liveKitJoin,
    })).toBe(1);
    expect(activeDmRailCallCount({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-call",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    }, {
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-call",
      media: { audio: true, video: true },
      join: liveKitJoin,
    })).toBe(1);
  });

  test("shell surfaces pending retained group-call video media after failed cleanup", async () => {
    markMucCallSessionTerminatePending({
      roomJid: "general@conference.example.com",
      sid: "muc-video-retry",
      selfFullJid: "alice@example.com/web",
      media: { audio: true, video: true },
      now: new Date("2026-05-26T12:00:00.000Z"),
    });

    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: { fullJid: "alice@example.com/web" },
            session: { username: "alice", jid: "alice@example.com" },
          },
          waddles: {
            mucServiceJid: { value: "conference.example.com" },
            sortedSpaces: { value: [] },
            sortedChannels: { value: [] },
            isLoadingStructure: { value: false },
          },
          selfDomain: { value: "example.com" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: () => undefined,
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      })
    );

    expect(setupBindingRefValue(bindings, "retainedMucCallParticipantsStore")).toEqual({
      "general@conference.example.com": ["alice"],
    });
    expect(setupBindingRefValue(bindings, "retainedMucCallMediaStore")).toEqual({
      "general@conference.example.com": { audio: true, video: true },
    });
    expect(setupBindingRefValue<{ callMediaByRoom: Record<string, CallMedia> }>(
      bindings,
      "homeDashboardProps",
    ).callMediaByRoom).toEqual({
      "general@conference.example.com": { audio: true, video: true },
    });
  });

  test("shell keeps live group-call media authoritative over stale pending cleanup media", async () => {
    markMucCallSessionTerminatePending({
      roomJid: "general@conference.example.com",
      sid: "muc-video-retry",
      selfFullJid: "alice@example.com/web",
      media: { audio: true, video: true },
      now: new Date("2026-05-26T12:00:00.000Z"),
    });
    applyMucCallPresence({
      from: "general@conference.example.com/alice",
      muc_jid: "alice@example.com/web",
      muji: { preparing: false, active: true, audio: true, video: false },
    });

    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: { fullJid: "alice@example.com/web" },
            session: { username: "alice", jid: "alice@example.com" },
          },
          waddles: {
            mucServiceJid: { value: "conference.example.com" },
            sortedSpaces: { value: [] },
            sortedChannels: { value: [] },
            isLoadingStructure: { value: false },
          },
          selfDomain: { value: "example.com" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: () => undefined,
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      })
    );

    expect(setupBindingRefValue(bindings, "retainedMucCallMediaStore")).toEqual({
      "general@conference.example.com": { audio: true, video: false },
    });
    expect(setupBindingRefValue<{ callMediaByRoom: Record<string, CallMedia> }>(
      bindings,
      "homeDashboardProps",
    ).callMediaByRoom).toEqual({
      "general@conference.example.com": { audio: true, video: false },
    });
  });

  test("home dashboard routes refreshed calls through reconnect, open-only, and fallback room actions", async () => {
    const emitted: unknown[][] = [];
    const validDmEntry = buildCallActivityDockEntries({
      channels: [],
      conversations: [{ peerJid: "bob@example.com", peerUsername: "Bob" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {},
      dmCallActivities: {
        "bob@example.com": {
          peerJid: "bob@example.com",
          remoteFullJid: "bob@example.com/phone",
          sid: "dm-live",
          media: { audio: true, video: true },
          join: liveKitJoinFor(),
          state: "accepted",
          direction: "incoming",
          updatedAt: "2026-05-25T12:00:00.000Z",
        },
      },
    })[0];
    const staleDmEntry = buildCallActivityDockEntries({
      channels: [],
      conversations: [{ peerJid: "carol@example.com", peerUsername: "Carol" }],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: {},
      dmCallActivities: {
        "carol@example.com": {
          peerJid: "carol@example.com",
          remoteFullJid: "carol@example.com/phone",
          sid: "dm-stale",
          media: { audio: true, video: false },
          join: liveKitJoinFor("alice@example.com/other"),
          state: "accepted",
          direction: "incoming",
          updatedAt: "2026-05-25T12:00:00.000Z",
        },
      },
    })[0];
    const fallbackRoomEntry = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["standup@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "standup@conference.example.com": 2 },
      dmCallActivities: {},
    })[0];
    const groupDmFallbackRoomEntry = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["group-dm-launch@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "group-dm-launch@conference.example.com": 2 },
      callMediaByRoom: { "group-dm-launch@conference.example.com": { audio: true, video: true } },
      dmCallActivities: {},
    })[0];
    if (!validDmEntry || !staleDmEntry || !fallbackRoomEntry || !groupDmFallbackRoomEntry) {
      throw new Error("expected call entries for dashboard routing test");
    }
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/HomeDashboard.vue", {
        spaces: [],
        channels: [],
        contacts: [],
        isLoading: false,
        channelUnreadMap: {},
        activeChannelJids: new Set(["standup@conference.example.com"]),
        managedMucDomain: "conference.example.com",
        callParticipantCounts: {
          "standup@conference.example.com": 2,
          "group-dm-launch@conference.example.com": 2,
        },
        dmConversations: [],
        selfFullJid: "alice@example.com/web",
      }, (...args) => {
        emitted.push(args);
      })
    );

    setupBindingFunction(bindings, "selectCallEntry")(validDmEntry);
    setupBindingFunction(bindings, "selectCallEntry")(staleDmEntry);
    setupBindingFunction(bindings, "selectCallEntry")(fallbackRoomEntry);
    setupBindingFunction(bindings, "selectCallEntry")(groupDmFallbackRoomEntry);

    expect(emitted).toEqual([
      ["reconnectDm", "bob@example.com", { audio: true, video: true }],
      ["selectContact", "carol@example.com"],
      ["joinChannelCall", null, "standup@conference.example.com", { audio: true, video: false }],
      ["joinGroupDmCall", "group-dm-launch@conference.example.com", { audio: true, video: true }],
    ]);
  });

  test("home dashboard uses hydrated group-DM names for active group-DM calls", async () => {
    const html = await renderVueComponent("../src/components/chat/HomeDashboard.vue", {
      spaces: [],
      channels: [],
      contacts: [],
      isLoading: false,
      channelUnreadMap: {},
      groupDms: [
        { id: "gdm-launch", name: "Launch crew", roomJid: "group-dm-launch@conference.example.com" },
      ],
      activeChannelJids: new Set(["group-dm-launch@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "group-dm-launch@conference.example.com": 2 },
      callParticipants: { "group-dm-launch@conference.example.com": ["alice", "bob"] },
      callMediaByRoom: { "group-dm-launch@conference.example.com": { audio: true, video: true } },
      dmConversations: [],
      selfFullJid: "alice@example.com/web",
    });

    expect(html).toContain("Launch crew");
    expect(html).not.toContain("group-dm-launch,");
  });

  test("home dashboard leaves retained local group calls without rejoining media", async () => {
    connectionStore.session = {
      username: "alice",
      jid: "alice@example.com",
    } as typeof connectionStore.session;
    connectionStore.client = {
      fullJid: "alice@example.com/web",
    } as unknown as typeof connectionStore.client;
    applyMucCallPresence({
      from: "standup@conference.example.com/alice",
      muc_jid: "alice@example.com/web",
      muji: { preparing: false, active: true },
    });
    const props = {
      spaces: [],
      channels: [],
      contacts: [],
      isLoading: false,
      channelUnreadMap: {},
      activeChannelJids: new Set(["standup@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "standup@conference.example.com": 1 },
      callParticipants: { "standup@conference.example.com": ["alice"] },
      dmConversations: [],
      selfFullJid: "alice@example.com/web",
    };
    const html = await renderVueComponent("../src/components/chat/HomeDashboard.vue", props);
    expect(html).toContain('aria-label="Leave standup huddle"');
    expect(html).toContain("Rejoin");
    expect(html).toContain("Leave");

    const fallbackRoomEntry = buildCallActivityDockEntries({
      channels: [],
      conversations: [],
      activeChannelId: null,
      activePeerJid: null,
      sidebarMode: "channels",
      activeChannelJids: new Set(["standup@conference.example.com"]),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "standup@conference.example.com": 1 },
      callParticipants: { "standup@conference.example.com": ["alice"] },
      dmCallActivities: {},
    })[0];
    if (!fallbackRoomEntry) throw new Error("expected fallback room entry");
    const emitted: unknown[][] = [];
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/HomeDashboard.vue", props, (...args) => {
        emitted.push(args);
      })
    );

    setupBindingFunction(bindings, "endCallEntry")(fallbackRoomEntry);

    expect(emitted).toEqual([
      ["leaveChannelCall", "standup@conference.example.com"],
    ]);
  });

  test("home dashboard channel rows join or open live calls through the call action model", async () => {
    const emitted: unknown[][] = [];
    const channel = { id: "general", name: "General", jid: "general@conference.example.com", spaceId: "team" };
    const props = {
      spaces: [],
      channels: [channel],
      contacts: [],
      isLoading: false,
      channelUnreadMap: {},
      activeChannelJids: new Set<string>(),
      managedMucDomain: "conference.example.com",
      callParticipantCounts: { "general@conference.example.com": 2 },
      callParticipants: { "general@conference.example.com": ["alice", "bob"] },
      callMediaByRoom: { "general@conference.example.com": { audio: true, video: true } },
      dmConversations: [],
      selfFullJid: "alice@example.com/web",
    };
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/HomeDashboard.vue", props, (...args) => {
        emitted.push(args);
      })
    );

    setupBindingFunction(bindings, "selectHomeChannel")(channel);
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-live",
      media: { audio: true, video: false },
      join: liveKitJoinFor(),
    });
    const busyBindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/HomeDashboard.vue", props, (...args) => {
        emitted.push(args);
      })
    );
    setupBindingFunction(busyBindings, "selectHomeChannel")(channel);

    expect(emitted).toEqual([
      ["joinChannelCall", "general", "general@conference.example.com", { audio: true, video: true }],
      ["selectChannel", "general", "general@conference.example.com"],
    ]);
  });

  test("shell join-call handler clears community surfaces before selecting a channel", async () => {
    const selected: unknown[][] = [];
    const ui = {
      activePage: { value: "chat" },
      activeCommunitySurface: { value: "feed" },
      actionError: { value: "" },
    };
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui,
          connectionStore: { client: null, session: null },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: () => undefined,
          selectChannel: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannelByRoomJid: (...args: unknown[]) => {
            selected.push(["room", ...args]);
          },
        },
      }),
    );

    setupBindingFunction(bindings, "joinChannelCallFromActivity")(
      "general",
      "general@conference.example.com",
      { audio: true, video: false },
    );

    expect(ui.activeCommunitySurface.value).toBe(null);
    expect(selected).toEqual([
      ["general", { roomJid: "general@conference.example.com" }],
    ]);
  });

  test("shell does not start pre-hydration group-DM calls when selection cannot resolve", async () => {
    const selected: unknown[][] = [];
    let ensureJoinedCalls = 0;
    const ui = {
      activePage: { value: "chat" },
      activeCommunitySurface: { value: "feed" },
      actionError: { value: "" },
    };
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui,
          connectionStore: {
            client: {
              fullJid: "alice@example.com/web",
              ensureJoined: async () => {
                ensureJoinedCalls += 1;
              },
              xmpp: {
                send_muji_session_initiate: async () => {
                  throw new Error("group-DM call should not start before selection resolves");
                },
              },
            },
            session: { username: "alice", jid: "alice@example.com" },
          },
          waddles: { mucServiceJid: { value: "conference.example.com" } },
          selfDomain: { value: "example.com" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: () => undefined,
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
          selectGroupDm: async (...args: unknown[]) => {
            selected.push(args);
            return false;
          },
        },
      }),
    );

    await loadAppChunk("emoji", async () => { throw new Error("stale import"); }).catch(() => {});
    try {
      expect(useServiceWorkerUpdate().canApplyUpdate.value).toBe(true);
      setupBindingFunction(bindings, "joinGroupDmCallFromActivity")(
        "group-dm-launch@conference.example.com",
        { audio: true, video: true },
      );
      expect(useServiceWorkerUpdate().canApplyUpdate.value).toBe(false);
      await Promise.resolve();
      expect(useServiceWorkerUpdate().canApplyUpdate.value).toBe(true);
    } finally {
      await loadAppChunk("emoji", async () => "restored");
    }

    expect(ui.activeCommunitySurface.value).toBe(null);
    expect(selected).toEqual([["group-dm-launch@conference.example.com"]]);
    expect(ensureJoinedCalls).toBe(0);
  });

  test("shell answer selects the DM and proceeds with the hydrated full JID", async () => {
    clearCallState();
    const now = new Date().toISOString();
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-ring",
        media: { audio: true, video: false },
        state: "ringing",
        direction: "incoming",
        updatedAt: now,
      },
    });
    const selected: unknown[][] = [];
    const sendCallProceed = mock(async () => undefined);
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: { fullJid: "alice@example.com/web", xmpp: { send_call_proceed: sendCallProceed } },
            session: null,
          },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    setupBindingFunction(bindings, "answerDmFromActivity")(
      "bob@example.com",
      "bob@example.com/phone",
      "dm-ring",
      { audio: true, video: false },
    );
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(selected).toEqual([["bob@example.com"]]);
    expect(sendCallProceed).toHaveBeenCalledWith("bob@example.com/phone", "dm-ring");
    expect($callState.get()).toMatchObject({
      phase: "incoming",
      from: "bob@example.com/phone",
      sid: "dm-ring",
      accepting: true,
    });
  });

  test("shell reconnect resumes only same-resource archived LiveKit calls", async () => {
    const client = refreshingClient("alice@example.com/web");
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-resume",
        media: { audio: true, video: true },
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });
    const selected: unknown[][] = [];
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client,
            session: null,
          },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    setupBindingFunction(bindings, "reconnectDmFromDock")(
      "bob@example.com",
      { audio: true, video: true },
    );
    await settled();

    expect(selected).toEqual([["bob@example.com"]]);
    expect(client.xmpp.refresh_call_token).toHaveBeenCalledWith("bob@example.com/phone", "dm-resume");
    expect($callState.get()).toEqual({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-resume",
      media: { audio: true, video: true },
      join: freshLiveKitJoinFor("alice@example.com/web"),
      initiator: "alice@example.com/web",
    });
  });

  test("shell reconnect uses the reactively published regenerated full JID", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-resume-regenerated",
        media: { audio: true, video: true },
        join: liveKitJoinFor("alice@example.com/recovered"),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });

    const selected: unknown[][] = [];
    const shellConnectionStore = shallowReactive({
      client: refreshingClient("alice@example.com/recovered"),
      selfFullJid: "alice@example.com/web",
      session: null,
    });
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: shellConnectionStore,
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    shellConnectionStore.selfFullJid = "alice@example.com/recovered";
    await nextTick();
    setupBindingFunction(bindings, "reconnectDmFromDock")(
      "bob@example.com",
      { audio: true, video: true },
    );
    await settled();

    expect(selected).toEqual([["bob@example.com"]]);
    expect($callState.get()).toEqual({
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/phone",
      sid: "dm-resume-regenerated",
      media: { audio: true, video: true },
      join: freshLiveKitJoinFor("alice@example.com/recovered"),
      initiator: "alice@example.com/recovered",
    });
  });

  test("shell end action terminates a recovered same-resource DM call", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-recovered-end",
        media: { audio: true, video: true },
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });
    const selected: unknown[][] = [];
    const sendCallSessionTerminate = mock(async () => undefined);
    const sendCallFinish = mock(async () => undefined);
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: {
              fullJid: "alice@example.com/web",
              xmpp: {
                send_call_session_terminate: sendCallSessionTerminate,
                send_call_finish: sendCallFinish,
              },
            },
            session: null,
          },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    setupBindingFunction(bindings, "endRecoveredDmFromActivity")("bob@example.com");
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(selected).toEqual([["bob@example.com"]]);
    expect(sendCallSessionTerminate).toHaveBeenCalledWith(
      "bob@example.com/phone",
      "dm-recovered-end",
      "success",
    );
    expect(sendCallFinish).toHaveBeenCalledWith(
      "bob@example.com/phone",
      "dm-recovered-end",
    );
    expect($dmCallActivities.get()["bob@example.com"]).toBeUndefined();
  });

  test("shell end action leaves recovered DM visible when teardown fails", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-recovered-retry",
        media: { audio: true, video: true },
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: new Date().toISOString(),
      },
    });
    const selected: unknown[][] = [];
    const sendCallSessionTerminateWithOutcome = mock(async () => ({ kind: "error" }));
    const sendCallFinish = mock(async () => undefined);
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: {
              fullJid: "alice@example.com/web",
              xmpp: {
                send_call_session_terminate_with_outcome: sendCallSessionTerminateWithOutcome,
                send_call_finish: sendCallFinish,
              },
            },
            session: null,
          },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    setupBindingFunction(bindings, "endRecoveredDmFromActivity")("bob@example.com");
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(selected).toEqual([["bob@example.com"]]);
    expect(sendCallSessionTerminateWithOutcome).toHaveBeenCalledWith(
      "bob@example.com/phone",
      "dm-recovered-retry",
      "success",
    );
    expect(sendCallFinish).not.toHaveBeenCalled();
    expect($dmCallActivities.get()["bob@example.com"]).toMatchObject({
      sid: "dm-recovered-retry",
      state: "accepted",
    });
  });

  test("shell reconnect leaves stale accepted activity open-only instead of sending a new propose", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        sid: "dm-stale",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });
    const selected: unknown[][] = [];
    const bindings = await suppressVueLifecycleSetupWarnings(() =>
      setupVueComponent("../src/components/chat/ChatReadyShell.vue", {
        controller: {
          ui: { activePage: { value: "chat" }, activeCommunitySurface: { value: null }, actionError: { value: "" } },
          connectionStore: {
            client: { fullJid: "alice@example.com/web" },
            session: null,
          },
          waddles: { mucServiceJid: { value: "" } },
          selfDomain: { value: "" },
          rosterContacts: {
            contacts: { value: [] },
            isLoadingContacts: { value: false },
          },
          messaging: {
            xmppStatus: { value: { kind: "online", detail: null } },
            mentionedChannelCounts: { value: {} },
            activeChannels: { value: new Set<string>() },
          },
          dmConversations: { conversations: { value: [] } },
          computedChannelUnreadMap: { value: {} },
          activeRightPanel: { value: null },
          activeThreadStack: { value: [] },
          communityEvents: { rsvp: () => undefined },
          closePinnedPanel: () => undefined,
          activateRightPanel: () => undefined,
          selectDm: (...args: unknown[]) => {
            selected.push(args);
          },
          selectChannel: () => undefined,
          selectChannelByRoomJid: () => undefined,
        },
      }),
    );

    setupBindingFunction(bindings, "reconnectDmFromDock")(
      "bob@example.com",
      { audio: true, video: true },
    );

    expect(selected).toEqual([["bob@example.com"]]);
    expect($callState.get()).toEqual({ phase: "idle" });
  });

  test("CallButton steps aside while the peer has call activity", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-call-1",
        media: { audio: true, video: true },
        join: liveKitJoinFor(),
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });
    connectionStore.client = { fullJid: "alice@example.com/web" } as unknown as typeof connectionStore.client;

    const html = await renderVueComponent("../src/components/calls/CallButton.vue", {
      peerBareJid: "bob@example.com",
    });

    // Answering and reconnecting belong to the conversation banner and toast.
    expect(html).not.toContain("Start voice call");
    expect(html).not.toContain("Reconnect");
  });

  test("renders activity-answered incoming calls as connecting in the toast", async () => {
    $callState.set({
      phase: "incoming",
      from: "bob@example.com/phone",
      sid: "dm-call-answering",
      media: { audio: true, video: false },
      accepting: true,
    });

    const html = await renderVueComponent("../src/components/calls/IncomingCallToast.vue", {});

    expect(html).toContain("Connecting");
    expect(html).toContain("disabled");
  });

  test("captions a room with its space and description, and marks a remote room's sigil", async () => {
    const html = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      channel: { id: "jdev", name: "jdev", description: "XMPP development" },
      location: { space: "Club", remoteServer: "example.org" },
    });
    expect(html).toContain('title="Club · XMPP development"');
    expect(html).not.toContain("example.org");
    expect(html).not.toContain("<nav");
    expect(html).toContain("lucide-globe");
  });

  test("header faces are their own buttons beside the details button", async () => {
    const html = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      channel: { id: "general", name: "General" },
      canManageChannels: true,
      memberCount: 1,
      members: [{ nick: "ana", name: "Ana", jid: "ana@example.com", avatarJid: null, presence: "online" }],
    });
    expect(html).toMatch(/<header [^>]*class="wd-header/);
    expect(html).toContain('role="group" aria-label="Members here"');
    expect(html).toMatch(/<button type="button"[^>]*aria-label="Ana · [^"]+"/);
    expect(html).not.toContain("tabindex");
    // No button nests inside another.
    expect(html).not.toMatch(/<button\b(?:(?!<\/button>)[\s\S])*<button\b/);
    expect(html).toContain('aria-label="Room settings"');
  });

  test("header says members are unavailable, not the user", async () => {
    const html = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      channel: { id: "general", name: "General" },
      memberCount: null,
      memberState: "unavailable",
    });
    expect(html).toContain("Members unavailable</span>");
  });

  test("renders the group call header button when only ContentArea's room JID is known", async () => {
    const withoutRoom = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      channel: { id: "general", name: "General" },
      callRoomJid: null,
    });
    const withRoom = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      channel: { id: "general", name: "General" },
      callRoomJid: "general@custom-muc.example.test",
    });

    // Every child SFC is stubbed here (tooltips included), so compare
    // stub counts: the room JID mounts exactly one more child — the
    // group call button.
    const countStubs = (html: string) => html.split('data-vue-stub="true"').length - 1;
    expect(countStubs(withRoom)).toBe(countStubs(withoutRoom) + 1);
  });

  test("an archived room's header says Archived and offers no call", async () => {
    const room = { id: "event-1", name: "Planning" };
    const render = (channel: Record<string, unknown>, callRoomJid: string | null) =>
      renderVueComponent("../src/components/chat/ChatHeader.vue", { ...chatHeaderBaseProps(), channel, callRoomJid });
    const open = await render(room, "event-1@muc.example.test");
    const archived = await render({ ...room, archived: true }, "event-1@muc.example.test");
    const noCall = await render(room, null);

    expect(open).not.toContain("Archived");
    expect(archived).toMatch(/title="This room is archived\. You can read it, but nothing new can be added\."[^>]*>Archived<\/span>/);
    // Children are stubbed: the archived room mounts one fewer, the group
    // call button, like a room that has no call to offer.
    const countStubs = (html: string) => html.split('data-vue-stub="true"').length - 1;
    expect(countStubs(archived)).toBe(countStubs(open) - 1);
    expect(countStubs(archived)).toBe(countStubs(noCall));
  });

  test("leaves DM call activity to the conversation banner, not the header", async () => {
    $dmCallActivities.set({
      "bob@example.com": {
        peerJid: "bob@example.com",
        remoteFullJid: "bob@example.com/phone",
        sid: "dm-live",
        media: { audio: true, video: true },
        state: "accepted",
        direction: "incoming",
        updatedAt: "2026-05-25T12:00:00.000Z",
      },
    });
    const html = await renderVueComponent("../src/components/chat/ChatHeader.vue", {
      ...chatHeaderBaseProps(),
      dmPeer: { peerJid: "bob@example.com", peerUsername: "Bob", presenceShow: "available" },
    });

    expect(html).not.toContain("Video call active");
    expect(html).toContain("online");
  });
});

function chatHeaderBaseProps(): Record<string, unknown> {
  return {
    waddle: { id: "team", name: "Team" },
    channel: null,
    dmPeer: null,
    isForumChannel: false,
    canManageChannels: false,
    memberCount: 0,
    memberState: "ready",
    members: [],
    connectionNotice: null,
    connectionStatusClasses: null,
    connectionStatusIcon: { name: "StatusIcon", render: () => null },
    xmppClient: null,
    notifySettings: {},
    showSearch: false,
    "onUpdate:showSearch": () => undefined,
    showPinnedPanel: false,
    "onUpdate:showPinnedPanel": () => undefined,
  };
}

function contentAreaBaseProps(): Record<string, unknown> {
  return {
    draft: "",
    forumTitle: "",
    pinnedPanelOpen: false,
    waddle: { id: "team", name: "Team" },
    channel: { id: "general", name: "General", jid: "general@conference.example.com", spaceId: "team" },
    roomJid: null,
    dmPeer: { peerJid: "bob@example.com", peerUsername: "Bob", presenceShow: "available" },
    sidebarMode: "channels",
    messages: [],
    firstUnseenId: null,
    xmppStatus: { state: "online" },
    actionError: "",
    errorActionLabel: null,
    updateAvailable: false,
    isApplyingUpdate: false,
    isLoadingMessages: false,
    isLoadingOlderMessages: false,
    hasOlderMessages: false,
    isSending: false,
    canManageChannels: false,
    memberCount: 0,
    memberState: "ready",
    typingUsers: [],
    currentUser: "alice",
    currentUserJid: "alice@example.com",
    selfFullJid: "alice@example.com/web",
    authorJidByNick: {},
    mentionCandidates: [],
    roomHats: {},
    roomAuthority: {},
    roomPresence: {},
    roomLastSeen: {},
    slowModeCooldown: 0,
    searchResults: [],
    isSearching: false,
    uploadProgress: { uploading: false, progress: 0, filename: "" },
    threadIndex: new Map(),
    xmppClient: null,
    notifySettings: {},
    reactionMode: null,
  };
}

async function renderCallActivityDock(props: Record<string, unknown>) {
  return renderVueComponent("../src/components/calls/CallActivityDock.vue", props);
}

async function renderVueComponent(path: string, props: Record<string, unknown>) {
  const component = await loadVueComponent(path);
  return renderToString(createSSRApp({ render: () => h(component, props) }));
}

async function setupVueComponent(
  path: string,
  props: Record<string, unknown>,
  emit: (...args: unknown[]) => void = () => undefined,
): Promise<Record<string, unknown>> {
  const component = await loadVueComponent(path, { inlineTemplate: false }) as {
    setup?: (
      props: Record<string, unknown>,
      context: {
        emit: (...args: unknown[]) => void;
        expose: () => void;
        attrs: Record<string, unknown>;
        slots: Record<string, unknown>;
      },
    ) => Record<string, unknown>;
  };
  const setup = component.setup;
  if (!setup) throw new Error(`${path} has no setup function`);
  // Run providers and disposal hooks in an actual component scope while
  // exposing its bindings to the test without rendering the full shell.
  let bindings!: Record<string, unknown>;
  await renderToString(createSSRApp({
    setup() {
      setupScopes.push(getCurrentScope()!);
      bindings = setup(props, { emit, expose: () => undefined, attrs: {}, slots: {} });
      return () => null;
    },
  }));
  return bindings;
}

function setupBindingFunction(
  bindings: Record<string, unknown>,
  key: string,
): (...args: unknown[]) => unknown {
  const binding = bindings[key];
  if (typeof binding !== "function") {
    throw new Error(`Expected setup binding ${key} to be a function`);
  }
  return binding as (...args: unknown[]) => unknown;
}

function setupBindingRefValue<T = unknown>(
  bindings: Record<string, unknown>,
  key: string,
): T {
  const binding = bindings[key];
  if (!binding || typeof binding !== "object" || !("value" in binding)) {
    throw new Error(`Expected setup binding ${key} to be a ref`);
  }
  return (binding as { value: T }).value;
}

async function suppressVueLifecycleSetupWarnings<T>(fn: () => Promise<T>): Promise<T> {
  const originalWarn = console.warn;
  console.warn = (...args: unknown[]) => {
    const message = String(args[0] ?? "");
    if (
      message.includes("onMounted is called when there is no active component instance") ||
      message.includes("onBeforeUnmount is called when there is no active component instance") ||
      message.includes("onUnmounted is called when there is no active component instance")
    ) {
      return;
    }
    originalWarn(...args);
  };
  try {
    return await fn();
  } finally {
    console.warn = originalWarn;
  }
}

async function loadVueComponent(path: string, options: { inlineTemplate?: boolean } = {}) {
  const filename = new URL(path, import.meta.url);
  const source = readFileSync(filename, "utf8");
  const { descriptor } = parse(source, { filename: filename.pathname });
  const script = compileScript(descriptor, {
    id: filename.pathname,
    inlineTemplate: options.inlineTemplate ?? true,
  });

  const tempDir = mkdtempSync(join(tmpdir(), "waddle-vue-component-"));
  try {
    const compiled = [
      rewriteImports(script.content.replace("export default", "const __sfc__ ="), filename),
      "export default __sfc__;",
    ].join("\n");

    const js = ts.transpileModule(compiled, {
      compilerOptions: {
        module: ts.ModuleKind.ESNext,
        target: ts.ScriptTarget.ES2022,
        verbatimModuleSyntax: false,
      },
    }).outputText;
    const modulePath = join(tempDir, "Component.mjs");
    writeFileSync(modulePath, js);
    const component = await import(pathToFileURL(modulePath).href);
    return component.default;
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
}

function rewriteImports(code: string, importer: URL): string {
  return code.replace(/from\s+["']([^"']+)["']/g, (_match, specifier: string) =>
    `from ${JSON.stringify(resolveModuleSpecifier(specifier, importer))}`);
}

function resolveModuleSpecifier(specifier: string, importer: URL): string {
  if (specifier.startsWith("@/")) {
    return moduleUrlForPath(resolveSourcePath(new URL(`../src/${specifier.slice(2)}`, import.meta.url).pathname));
  }
  if (specifier.startsWith(".")) {
    return moduleUrlForPath(resolveSourcePath(new URL(specifier, importer).pathname));
  }
  return import.meta.resolve(specifier);
}

function resolveSourcePath(basePath: string): string {
  const candidates = [
    basePath,
    `${basePath}.ts`,
    `${basePath}.tsx`,
    `${basePath}.js`,
    `${basePath}.mjs`,
    `${basePath}.vue`,
    `${basePath}.json`,
    `${basePath}/index.ts`,
  ];
  const resolved = candidates.find((candidate) => existsSync(candidate));
  if (!resolved) throw new Error(`Unable to resolve test SFC import: ${basePath}`);
  return resolved;
}

function moduleUrlForPath(resolvedPath: string): string {
  if (!resolvedPath.endsWith(".vue")) return pathToFileURL(resolvedPath).href;
  if (resolvedPath.endsWith("/components/calls/ConversationCallBanner.vue")) {
    return new URL("./helpers/conversation-call-banner-stub.ts", import.meta.url).href;
  }
  return new URL("./helpers/vue-sfc-stub.ts", import.meta.url).href;
}

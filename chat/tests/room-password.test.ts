import { readFileSync } from "node:fs";
import { describe, expect, mock, test } from "bun:test";
import type { WaddleSession } from "../src/lib/server-auth";
import { BrowserXmppClient } from "../src/lib/xmpp-client";
import { configureMucRoom, createMucRoom, fetchMucRoomAccess } from "../src/lib/xmpp/protocol-helpers";
import { withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";
import { createNotifySettingsStore } from "../src/lib/notify-settings";
import { renderVueComponent } from "./helpers/render-vue-sfc";

function withXml(run: () => Promise<void>): Promise<void> {
  return withFakeDomParser(() => withFakeXmlDocument(run));
}

const ownerForm = (fields: string) =>
  `<iq type="result"><query xmlns="http://jabber.org/protocol/muc#owner"><x xmlns="jabber:x:data" type="form">${fields}</x></query></iq>`;
const field = (name: string, value?: string) =>
  `<field var="${name}">${value === undefined ? "" : `<value>${value}</value>`}</field>`;

function recordingClient(getResponse: string) {
  const sent: string[] = [];
  return {
    sent,
    client: {
      join_room: mock(async () => undefined),
      leave_room: mock(async () => undefined),
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return xml.includes('type="get"') ? getResponse : "<iq type='result'/>";
      },
    },
  };
}

describe("owner form access fields", () => {
  test("configureMucRoom submits listed, members-only and a new password", async () => withXml(async () => {
    const { client, sent } = recordingClient(ownerForm(field("muc#roomconfig_roomsecret") + field("muc#roomconfig_publicroom", "1")));
    await configureMucRoom(client, "dev@muc.test", {
      name: "Dev",
      isPublic: false,
      membersOnly: true,
      password: "hunter2",
    });
    const set = sent[1] ?? "";
    expect(set).toContain('var="muc#roomconfig_publicroom"><value>0</value>');
    expect(set).toContain('var="muc#roomconfig_membersonly"><value>1</value>');
    expect(set).toContain('var="muc#roomconfig_passwordprotectedroom"><value>1</value>');
    expect(set).toContain('var="muc#roomconfig_roomsecret"><value>hunter2</value>');
  }));

  test("configureMucRoom leaves the password alone unless asked", async () => withXml(async () => {
    const { client, sent } = recordingClient(ownerForm(field("muc#roomconfig_passwordprotectedroom", "1")));
    await configureMucRoom(client, "dev@muc.test", { name: "Dev", password: "   " });
    expect(sent[1]).toContain('var="muc#roomconfig_passwordprotectedroom"><value>1</value>');
    expect(sent[1]).not.toContain("roomsecret");
  }));

  test("configureMucRoom removes the password", async () => withXml(async () => {
    const { client, sent } = recordingClient(ownerForm(field("muc#roomconfig_passwordprotectedroom", "1") + field("muc#roomconfig_roomsecret")));
    await configureMucRoom(client, "dev@muc.test", { name: "Dev", removePassword: true });
    expect(sent[1]).toContain('var="muc#roomconfig_passwordprotectedroom"><value>0</value>');
    expect(sent[1]).not.toContain("roomsecret");
  }));

  test("createMucRoom submits the access fields", async () => withXml(async () => {
    const { client, sent } = recordingClient(ownerForm(""));
    await createMucRoom(client, "muc.test", {
      roomLocalpart: "vault",
      nick: "alice",
      name: "Vault",
      password: "s3cret",
      membersOnly: true,
    });
    expect(sent[0]).toContain('var="muc#roomconfig_roomsecret"><value>s3cret</value>');
    expect(sent[0]).toContain('var="muc#roomconfig_membersonly"><value>1</value>');
    expect(sent[0]).not.toContain("publicroom");
  }));

  test("fetchMucRoomAccess reads the flags and never a secret", async () => withXml(async () => {
    const { client } = recordingClient(ownerForm(
      field("muc#roomconfig_publicroom", "0")
      + field("muc#roomconfig_membersonly", "1")
      + field("muc#roomconfig_passwordprotectedroom", "1")
      + field("muc#roomconfig_roomsecret"),
    ));
    expect(await fetchMucRoomAccess(client, "dev@muc.test")).toEqual({
      isPublic: false,
      membersOnly: true,
      passwordProtected: true,
    });
  }));
});

describe("joining a password-protected room", () => {
  function connected() {
    const client = new BrowserXmppClient({
      username: "alice",
      jid: "alice@example.com/desktop",
      session_id: "tok",
      xmpp_websocket_url: "wss://example.com/ws",
    } as WaddleSession);
    const state = client as unknown as {
      xmpp: unknown;
      connected: boolean;
      fullJid: string;
      wireEvents: (xmpp: unknown) => void;
    };
    let onPresence: ((p: { from?: string; presence_type?: string; muc_jid?: string }) => void) | null = null;
    const joinRoom = mock(async (_room: string, _nick: string, password?: string) => {
      if (password === "right") {
        queueMicrotask(() => onPresence?.({ from: "vault@muc.test/alice", presence_type: "available", muc_jid: state.fullJid }));
      } else {
        throw new Error("not-authorized");
      }
    });
    const xmpp = { join_room: joinRoom, set_on_presence(cb: typeof onPresence) { onPresence = cb; } };
    state.xmpp = xmpp;
    state.connected = true;
    state.wireEvents(xmpp);
    return { client, joinRoom };
  }

  test("sends the entered password and forgets a rejected one", async () => {
    const { client, joinRoom } = connected();
    await expect(client.joinRoomWithPassword("vault@muc.test", "wrong")).rejects.toThrow();
    expect(joinRoom).toHaveBeenLastCalledWith("vault@muc.test", "alice", "wrong");
    await client.joinRoomWithPassword("vault@muc.test", "right");
    expect(joinRoom).toHaveBeenLastCalledWith("vault@muc.test", "alice", "right");
  });

  test("an ordinary join carries no password", async () => {
    const { client, joinRoom } = connected();
    await client.ensureJoined("open@muc.test").catch(() => undefined);
    expect(joinRoom).toHaveBeenLastCalledWith("open@muc.test", "alice");
  });
});

describe("password UI", () => {
  test("the timeline offers a password form for a not-authorized room only", async () => {
    const base = {
      draft: "",
      forumTitle: "",
      pinnedPanelOpen: false,
      waddle: { id: "space", name: "Space" },
      channel: { id: "vault", name: "Vault", jid: "vault@muc.test", spaceId: "space" },
      roomJid: "vault@muc.test",
      dmPeer: null,
      sidebarMode: "channels",
      messages: [],
      firstUnseenId: null,
      xmppStatus: { state: "online" },
      actionError: "",
      errorActionLabel: null,
      channelAccessRequired: true,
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
      searchResults: [],
      isSearching: false,
      uploadProgress: { uploading: false, progress: 0, filename: "" },
      currentUser: "alice",
      currentUserJid: "alice@example.com",
      selfFullJid: "alice@example.com/web",
      selfDomain: "example.com",
      avatarUrlByAuthor: {},
      authorJidByNick: {},
      mentionCandidates: [],
      roomHats: {},
      roomAuthority: {},
      roomPresence: {},
      roomLastSeen: {},
      slowModeCooldown: 0,
      threadIndex: new Map(),
      xmppClient: null,
      notifySettings: createNotifySettingsStore(),
      reactionMode: null,
    };
    const render = (extra: Record<string, unknown>) =>
      renderVueComponent("../src/components/chat/ContentArea.vue", { ...base, ...extra }, import.meta.url);
    const prompted = await render({ channelAccessCondition: "not-authorized", joinWithPassword: async () => {} });
    expect(prompted).toContain("This room needs a password");
    expect(prompted).toContain('type="password"');
    const denied = await render({ channelAccessCondition: "registration-required", joinWithPassword: async () => {} });
    expect(denied).not.toContain('type="password"');
  });

  test("the access fields show the indicator, change and remove controls without the secret", async () => {
    const render = (props: Record<string, unknown>) =>
      renderVueComponent("../src/components/modals/RoomAccessFields.vue", { idPrefix: "t", ...props }, import.meta.url);
    const protectedRoom = await render({ value: { is_public: false, members_only: true, password: "" }, passwordProtected: true });
    expect(protectedRoom).toContain("Password protected");
    expect(protectedRoom).toContain("Change password");
    expect(protectedRoom).toContain("Remove password");
    expect(protectedRoom).toContain('type="password"');
    // One Public / Private choice; the password sits under "Advanced", open when the room has one.
    expect(protectedRoom).toMatch(/aria-pressed="true"[^>]*>(?:(?!<\/button>)[\s\S])*Private/);
    expect(protectedRoom).toMatch(/aria-pressed="false"[^>]*>(?:(?!<\/button>)[\s\S])*Public/);
    expect(protectedRoom).toContain("<details");
    expect(protectedRoom).toMatch(/<details[^>]* open/);
    expect(protectedRoom).toContain("Advanced");
    expect(protectedRoom).not.toContain("Listed in discovery");
    expect(protectedRoom).not.toMatch(/<input[^>]*type="password"[^>]*value=/);
    const open = await render({ value: {} });
    expect(open).not.toContain("Password protected");
    expect(open).not.toContain("Remove password");
    expect(open).toContain("Password (optional)");
    expect(open).toMatch(/aria-pressed="true"[^>]*>(?:(?!<\/button>)[\s\S])*Public/);
    expect(open).not.toMatch(/<details[^>]* open/);
    expect(open).not.toContain("Custom:");
    // A mixed configuration is neither choice and is named in one line.
    const mixed = await render({ value: { is_public: true, members_only: true } });
    expect(mixed).not.toContain('aria-pressed="true"');
    expect(mixed).toContain("Custom: listed but members only.");
    expect(await render({ value: { is_public: false, members_only: false } }))
      .toContain("Custom: unlisted but open to anyone with the address.");
    // Clicking a choice always writes both settings, also from a mix.
    const source = readFileSync(new URL("../src/components/modals/RoomAccessFields.vue", import.meta.url), "utf8");
    expect(source).not.toContain("if (next === access.value) return;");
  });

  test("the create and edit dialogs mount the access fields", () => {
    const read = (p: string) => readFileSync(new URL(p, import.meta.url), "utf8");
    const create = read("../src/components/modals/CreateChannelDialog.vue");
    expect(create).toContain("<RoomAccessFields");
    expect(create).toContain('v-if="roomForm"');
    const edit = read("../src/components/modals/EditChannelDialog.vue");
    expect(edit).toContain("<RoomAccessFields");
    expect(edit).toContain(':password-protected="form.password_protected"');
    expect(edit).toContain('v-if="form.is_public !== undefined"');
  });

  test("the admin dialogs expose a write-only password and the protected indicator", () => {
    const read = (p: string) => readFileSync(new URL(p, import.meta.url), "utf8");
    const create = read("../src/components/admin/ChannelCreateDialog.vue");
    // Both mount the access fields the chat dialogs use, which own the password input.
    expect(create).toContain("<RoomAccessFields");
    expect(create).toContain("password: access.value.password || null");
    const drawer = read("../src/components/admin/ChannelDetailDrawer.vue");
    expect(drawer).toContain("<RoomAccessFields");
    expect(drawer).toContain(':password-protected="passwordProtected"');
    expect(drawer).toContain('{ password: "" }');
    expect(drawer).not.toContain("newPassword.value = props.channel");
    expect(read("../src/components/admin/ChannelsPanel.vue")).toContain("entry.password_protected");
  });
});

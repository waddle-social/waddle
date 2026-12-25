import { describe, expect, mock, test } from "bun:test";
import { nextTick, ref } from "vue";
import { applyDiscoInfoToChannel } from "../src/lib/xmpp/discovery";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";
import { useWaddleDirectory } from "../src/waddles/directory";
import { discoInfoXml, withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";
import { renderVueComponentWithTeleports } from "./helpers/render-vue-sfc";

// Wire shapes: server/docs/specs/waiting-room-level.md
const FIELD = "{urn:waddle:roomconfig}waitingroom";
const ROOM = "general@conference.example.com";
const levelField = (value: string) =>
  `<field var="${FIELD}" type="list-single"><option label="Only guests wait"><value>off</value></option>`
  + `<option label="Guests and outside visitors wait"><value>outsiders</value></option>`
  + `<option label="Everyone except moderators waits"><value>everyone</value></option><value>${value}</value></field>`;

describe("the room's level in its public information (#3337)", () => {
  const channel = (fields: Array<[string, string]>) => applyDiscoInfoToChannel(
    { id: "general", name: "General", jid: ROOM, channelType: "text", position: 0 },
    { identities: [], features: [], fields: new Map(fields) },
  );

  test.each(["off", "outsiders", "everyone"])("%s is read", (level) => {
    expect(channel([[FIELD, level]]).waitingRoom as string).toBe(level);
  });

  test("a room that says nothing, or something unknown, has no level to show", () => {
    expect(channel([])).not.toHaveProperty("waitingRoom");
    expect(channel([[FIELD, "nobody"]])).not.toHaveProperty("waitingRoom");
  });
});

describe("the level in Room settings (#3337)", () => {
  /** The open room's settings, over an owner form with `fields`. */
  async function settings(
    fields: string,
    run: (w: ReturnType<typeof useWaddleDirectory>, submitted: () => string) => Promise<void>,
    onSet: () => string = () => '<iq type="result"/>',
  ) {
    await withFakeDomParser(() => withFakeXmlDocument(async () => {
      const sent: string[] = [];
      const client = {
        listRoomMembers: mock(async () => []),
        listRoomBots: mock(async () => []),
        discoverTopology: mock(async () => ({
          spaces: [],
          rooms: [{ id: "general", name: "General", jid: ROOM, channelType: "text", position: 0, waitingRoom: "outsiders" }],
        })),
        agent: null,
        async send_raw_iq(xml: string) {
          sent.push(xml);
          return xml.includes('type="get"')
            ? `<iq type="result"><query xmlns="http://jabber.org/protocol/muc#owner"><x xmlns="jabber:x:data" type="form">${fields}</x></query></iq>`
            : onSet();
        },
      } as unknown as BrowserXmppClient;
      const w = useWaddleDirectory(ref(client), ref(null), String, ref(""), () => {});
      await w.loadStructure();
      await w.loadChannelAccessSettings();
      await run(w, () => sent.findLast((xml) => xml.includes('type="set"')) ?? "");
    }));
  }
  const submits = (level: string) => `var="${FIELD}"><value>${level}</value>`;

  test("the level in force is read from the owner form", () => settings(levelField("everyone"), async (w) => {
    expect(w.editChannelForm.value.waitingRoom).toBe("everyone");
    expect(w.editChannelForm.value.newWaitingRoom).toBeUndefined();
  }));

  test("an owner's choice is saved, and everybody here sees it", () => settings(levelField("outsiders"), async (w, submitted) => {
    w.editChannelForm.value.newWaitingRoom = "everyone";
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).toContain(submits("everyone"));
    expect(w.currentChannel.value?.waitingRoom).toBe("everyone");
  }));

  test("saving something else sends no level, so another owner's change at that moment stands", () => settings(levelField("outsiders"), async (w, submitted) => {
    w.editChannelForm.value.name = "Renamed";
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).toContain("Renamed");
    expect(submitted()).not.toContain(FIELD);
  }));

  test("a room whose form does not offer the level is never sent one", () => settings("", async (w, submitted) => {
    expect(w.editChannelForm.value.waitingRoom).toBeUndefined();
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).not.toContain(FIELD);
  }));

  test("a refused save changes nothing here", () => settings(levelField("outsiders"), async (w) => {
    w.editChannelForm.value.newWaitingRoom = "off";
    expect(await w.updateChannel()).toBe(false);
    expect(w.currentChannel.value?.waitingRoom).toBe("outsiders");
  }, () => { throw new Error("not-acceptable"); }));
});

async function render(path: string, props: Record<string, unknown>): Promise<string> {
  const { html, teleports } = await renderVueComponentWithTeleports(path, { open: true, ...props }, import.meta.url);
  return html + Object.values(teleports).join("");
}

describe("the level when the room's information is opened (#3337)", () => {
  /** A room listed with `outsiders`, whose public information now says `answer`. */
  async function opened(answer: () => string, run: (w: ReturnType<typeof useWaddleDirectory>) => Promise<void>) {
    await withFakeDomParser(async () => {
      const client = {
        listRoomMembers: mock(async () => []),
        listRoomBots: mock(async () => []),
        discoverTopology: mock(async () => ({
          spaces: [],
          rooms: [{ id: "general", name: "General", jid: ROOM, channelType: "text", position: 0, waitingRoom: "outsiders" }],
        })),
        agent: null,
        send_raw_iq: async () => answer(),
      } as unknown as BrowserXmppClient;
      const w = useWaddleDirectory(ref(client), ref(null), String, ref(""), () => {});
      await w.loadStructure();
      await run(w);
    });
  }

  test("a level another owner set since is shown, and a form being edited is left alone", () =>
    opened(() => discoInfoXml({ fields: { [FIELD]: "everyone" } }), async (w) => {
      w.editChannelForm.value.name = "Half typed";
      await w.refreshRoomSettings();
      await nextTick();
      expect(w.currentChannel.value?.waitingRoom).toBe("everyone");
      expect(w.editChannelForm.value.name).toBe("Half typed");
    }));

  test("a room that no longer says its level shows none", () => opened(() => discoInfoXml(), async (w) => {
    await w.refreshRoomSettings();
    expect(w.currentChannel.value?.waitingRoom).toBeUndefined();
  }));

  test("an unanswered question keeps what was known", () => opened(() => { throw new Error("timeout"); }, async (w) => {
    await w.refreshRoomSettings();
    expect(w.currentChannel.value?.waitingRoom).toBe("outsiders");
  }));
});

describe("the level in the dialogs (#3337)", () => {
  const roomSettings = (form: Record<string, unknown>, extra: Record<string, unknown> = {}) =>
    render("../src/components/modals/EditChannelDialog.vue", {
      channel: { id: "general", name: "General", jid: ROOM, waitingRoom: "outsiders" },
      form: { name: "General", description: "", position: 0, ...form },
      isSubmitting: false,
      spaces: [],
      canMoveChannel: false,
      canDelete: false,
      ...extra,
    });
  const group = (html: string) => /<div[^>]*role="group"[^>]*aria-labelledby="edit-channel-waiting-room-label"[\s\S]*/.exec(html)?.[0] ?? "";
  const pressed = (html: string) =>
    [...group(html).matchAll(/<button[^>]*aria-pressed="(true|false)"[^>]*>([\s\S]*?)<\/button>/g)]
      .map(([, on, text]) => [text.replace(/<[^>]*>/g, " ").trim().split(/\s+/)[0], on]);

  test("an owner chooses between the three levels, each with who waits and who walks in", async () => {
    const html = await roomSettings({ waitingRoom: "outsiders" });
    expect(html).toContain('id="edit-channel-waiting-room-label"');
    expect(pressed(html)).toEqual([["Off", "false"], ["Outsiders", "true"], ["Everyone", "false"]]);
    expect(group(html).match(/[Gg]uests/g)?.length).toBeGreaterThanOrEqual(3);
    expect(group(html)).toContain("Everyone on this room’s own server walks in");
  });

  test("the choice not saved yet is the one marked", async () => {
    expect(pressed(await roomSettings({ waitingRoom: "outsiders", newWaitingRoom: "off" })))
      .toEqual([["Off", "true"], ["Outsiders", "false"], ["Everyone", "false"]]);
  });

  test("nobody gets the choice where the owner form did not offer it", async () => {
    // An admin's form is refused; a room without a stored level leaves the field out.
    expect(group(await roomSettings({}, { accessError: "Only the room's owner can change who can join." }))).toBe("");
    expect(group(await roomSettings({ is_public: true, members_only: false }))).toBe("");
  });

  const members = (waitingRoom?: string) => render("../src/components/modals/MemberManagement.vue", {
    roomName: "General",
    waitingRoom,
    members: [],
    inferredMemberJids: new Set<string>(),
    memberState: "ready",
    memberQuery: "",
    newMemberAffiliation: "member",
    searchResults: [],
    isSearching: false,
    canManageMembers: false,
  });

  test("everybody reads the level in the room's information, and cannot change it there", async () => {
    const html = await members("everyone");
    expect(html).toContain("Huddle waiting room: Everyone");
    expect(html).toContain("Only the room’s moderators walk in.");
    expect(html).not.toContain("aria-pressed");
  });

  test("a room that does not say its level shows none", async () => {
    expect(await members()).not.toContain("waiting room");
  });

  test("the details drawer on a phone shows it too", async () => {
    const drawer = (waitingRoom?: string) => render("../src/components/chat/ChatMobileDrawers.vue", {
      controller: {
        ui: { activePage: ref("chat"), showMobileDetails: ref(true), showMembers: ref(false) },
        waddles: { currentSpace: ref(null), currentChannel: ref({ id: "general", name: "General", waitingRoom }) },
        memberCountLabel: ref("2"),
        channelExtensionRoutes: ref([]),
        activeExtensionRouteKey: ref(null),
        activeRightPanel: ref(null),
        selectExtensionRoute: () => {},
        goBack: () => {},
      },
    });
    expect(await drawer("off")).toContain("Huddle waiting room: Off");
    expect(await drawer()).not.toContain("waiting room");
  });
});

import { describe, expect, mock, test } from "bun:test";
import { ref } from "vue";
import { useWaddleDirectory } from "../src/waddles/directory";
import { browserClientOver } from "./helpers/browser-client";
import { withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";

const ROOM = "general@conference.example.com";
const NAME = "muc#roomconfig_roomname";
const DESCRIPTION = "muc#roomconfig_roomdesc";

const field = (name: string, value: string) => `<field var="${name}"><value>${value}</value></field>`;

/** An owner in a room the list names without a description, whose owner form has one. */
function room(
  ownerForm: () => string,
  run: (w: ReturnType<typeof useWaddleDirectory>, submitted: () => string) => Promise<void>,
) {
  return withFakeDomParser(() => withFakeXmlDocument(async () => {
    const sent: string[] = [];
    const client = browserClientOver({
      async send_raw_iq(xml) {
        sent.push(xml);
        return xml.includes('type="get"') ? ownerForm() : '<iq type="result"/>';
      },
    }, {
      listRoomMembers: mock(async () => []),
      listRoomBots: mock(async () => []),
      discoverTopology: mock(async () => ({
        spaces: [],
        rooms: [{ id: "general", name: "General", jid: ROOM, channelType: "text", position: 0 }],
      })),
    });
    const w = useWaddleDirectory(ref(client), ref(null), String, ref(""), () => {});
    await w.loadStructure();
    await run(w, () => sent.findLast((xml) => xml.includes('type="set"')) ?? "");
  }));
}
const form = (description = "All about it") => `<iq type="result"><query xmlns="http://jabber.org/protocol/muc#owner"><x xmlns="jabber:x:data" type="form">`
  + `${field(NAME, "General")}${field(DESCRIPTION, description)}</x></query></iq>`;
const submits = (description: string) => `var="${DESCRIPTION}"><value>${description}</value>`;

describe("a room's description in Room settings", () => {
  test("is shown, and kept when something else is saved", () => room(() => form(), async (w, submitted) => {
    await w.loadChannelAccessSettings();
    expect(w.editChannelForm.value.description).toBe("All about it");
    w.editChannelForm.value.name = "Renamed";
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).toContain("Renamed");
    expect(submitted()).toContain(submits("All about it"));
  }));

  test("is kept by a save made before the settings were loaded", () => room(() => form(), async (w, submitted) => {
    w.editChannelForm.value.name = "Renamed";
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).toContain(submits("All about it"));
  }));

  test("is replaced by what the owner types, before the settings load as well", () => room(() => form(), async (w, submitted) => {
    w.editChannelForm.value.description = "Something new";
    await w.loadChannelAccessSettings();
    expect(w.editChannelForm.value.description).toBe("Something new");
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).toContain(submits("Something new"));
  }));

  test("with spaces around it is not a change of the owner's", () => {
    let description = "  All about it  ";
    return room(() => form(description), async (w, submitted) => {
      await w.loadChannelAccessSettings();
      description = "Changed by another owner";
      w.editChannelForm.value.name = "Renamed";
      expect(await w.updateChannel()).toBe(true);
      expect(submitted()).toContain(submits("Changed by another owner"));
    });
  });

  test("goes when the owner clears it", () => room(() => form(), async (w, submitted) => {
    await w.loadChannelAccessSettings();
    w.editChannelForm.value.description = "";
    expect(await w.updateChannel()).toBe(true);
    expect(submitted()).not.toContain("All about it");
  }));
});

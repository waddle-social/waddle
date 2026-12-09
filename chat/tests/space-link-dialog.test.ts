import { describe, expect, test } from "bun:test";
import { ref } from "vue";
import type { RemoteCommunities } from "../src/waddles/remote-communities";
import { renderVueComponentWithTeleports } from "./helpers/render-vue-sfc";

const ROOM = "lab@rooms.kelp.test";

/** The dialog with `ROOM` looked up, opened to link a room into the Space "Mine". */
async function render(suggestions: { spaceId: string; roomJid: string }[] = []): Promise<string> {
  const remote = {
    lookup: ref({
      state: "found",
      address: { kind: "room", roomJid: ROOM },
      description: {
        kind: "room",
        roomJid: ROOM,
        name: "Lab",
        description: "Where the kelp grows",
        flags: { membersOnly: false, passwordProtected: false, hidden: false, moderated: false, nonAnonymous: false },
        parent: null,
      },
      content: null,
      contentFailure: null,
    }),
    rooms: ref([]),
    spaces: ref([]),
    browse: ref({ state: "idle" }),
    addProgress: ref({ state: "idle" }),
    servers: ref([]),
    isLoading: ref(false),
    load: async () => undefined,
  } as unknown as RemoteCommunities;
  const { html, teleports } = await renderVueComponentWithTeleports(
    "../src/components/modals/RemoteCommunitiesDialog.vue",
    {
      open: true,
      "onUpdate:open": () => undefined,
      remote,
      suggestions,
      homeSpaces: [{ id: "mine", name: "Mine" }],
      linkTarget: { id: "mine", name: "Mine" },
      linkRoom: async () => null,
    },
    import.meta.url,
  );
  return html + Object.values(teleports).join("");
}

describe("linking a room from another server into a Space", () => {
  test("a looked-up room is offered for the Space, beside joining it", async () => {
    const html = await render();
    expect(html).toContain("Link a room to Mine</h2>");
    expect(html).toContain("Look up a room on another server to link it to Mine.");
    expect(html).toContain("Link to Mine");
    expect(html).toContain("Where the kelp grows");
    expect(html).toContain("Join");
  });

  test("a room the Space already links is said to be in it", async () => {
    const html = await render([{ spaceId: "mine", roomJid: ROOM }]);
    expect(html).toContain("In Mine");
    expect(html).not.toContain("Add to Mine");
  });
});

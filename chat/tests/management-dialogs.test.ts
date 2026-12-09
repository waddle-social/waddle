// Room, space and member management: failures show inside the dialog they
// happened in, risky role changes are asked first, and the permission gates
// do not depend on which room happens to be selected.

import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { nextTick, ref } from "vue";
import type { MemberSummary } from "../src/lib/chat-types";
import type { WaddleSession } from "../src/lib/server-auth";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";
import { useWaddleDirectory } from "../src/waddles/directory";
import { useWaddleMembers } from "../src/waddles/members";
import { renderVueComponentWithTeleports } from "./helpers/render-vue-sfc";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");

const ALICE: MemberSummary = { jid: "alice@example.com", username: "alice", affiliation: "owner", joined_at: "" };
const BOB: MemberSummary = { jid: "bob@example.com", username: "bob", affiliation: "member", joined_at: "" };

function makeMembers(client: Partial<BrowserXmppClient>, spaceId: string | null = null) {
  const members = ref<MemberSummary[]>([ALICE, BOB]);
  const actionError = ref("");
  const api = useWaddleMembers(
    ref(client as BrowserXmppClient),
    ref(spaceId),
    ref<string | null>("general"),
    members,
    ref(true),
    (error) => (error instanceof Error ? error.message : String(error)),
    actionError,
    () => { actionError.value = ""; },
    async () => null,
  );
  return { api, members, actionError };
}

describe("useWaddleMembers", () => {
  test("a refused role change is reported, not thrown, and the list stays as the server has it", async () => {
    const listRoomMembers = mock(async () => [ALICE]);
    const { api, members, actionError } = makeMembers({
      setRoomAffiliation: mock(async () => { throw new Error("forbidden"); }),
      listRoomMembers,
    });
    const before = members.value;

    await api.updateMemberAffiliation(BOB, "admin");

    expect(actionError.value).toBe("forbidden");
    expect(listRoomMembers).not.toHaveBeenCalled();
    expect(members.value).toEqual([ALICE, BOB]);
    // A new array, so the row's select re-renders from the role the member still holds.
    expect(members.value).not.toBe(before);
  });

  test("add and remove report a refusal the same way, and a later success clears it", async () => {
    let refuse = true;
    const { api, members, actionError } = makeMembers({
      setRoomAffiliation: mock(async () => { if (refuse) throw new Error("not-allowed"); }),
      listRoomMembers: mock(async () => [ALICE]),
    });

    await api.addMember("carol@example.com");
    expect(actionError.value).toBe("not-allowed");
    await api.removeMember(BOB);
    expect(actionError.value).toBe("not-allowed");

    refuse = false;
    await api.removeMember(BOB);
    expect(actionError.value).toBe("");
    expect(members.value).toEqual([ALICE]);
  });

  test("people can be searched for a room that is in no space", async () => {
    const searchUsers = mock(async () => [
      { id: "carol@example.com", jid: "carol@example.com", username: "carol", display_name: null },
      { id: BOB.jid, jid: BOB.jid, username: "bob", display_name: null },
    ]);
    const { api } = makeMembers({ searchUsers }, null);

    api.memberQuery.value = "c";
    await nextTick();
    // Searching from the first keystroke, so the empty-results line never flashes mid-debounce.
    expect(api.isSearchingUsers.value).toBe(true);
    await new Promise((resolve) => setTimeout(resolve, 260));

    expect(searchUsers).toHaveBeenCalledTimes(1);
    // Existing members are not offered again.
    expect(api.memberSearchResults.value.map((user) => user.jid)).toEqual(["carol@example.com"]);
    expect(api.isSearchingUsers.value).toBe(false);
  });
});

function makeDirectory(topology: unknown, members: MemberSummary[] = []) {
  const client = {
    listRoomMembers: mock(async () => members),
    listRoomBots: mock(async () => []),
    discoverTopology: mock(async () => topology),
    agent: null,
  } as unknown as BrowserXmppClient;
  return useWaddleDirectory(
    ref(client),
    ref({ jid: "alice@example.com", username: "alice" } as WaddleSession),
    String,
    ref(""),
    () => undefined,
  );
}

const room = (id: string, spaceId?: string) => ({
  id,
  name: id,
  jid: `${id}@muc.example.com`,
  channelType: "text" as const,
  position: 0,
  ...(spaceId ? { spaceId } : {}),
});

describe("useWaddleDirectory permission gates", () => {
  test("a space owner is not offered room creation: the server grants it to its owner only", async () => {
    const w = makeDirectory({
      spaces: [{ id: "mine", name: "Mine", role: "owner" }, { id: "theirs", name: "Theirs", role: "member" }],
      rooms: [room("lobby", "theirs"), room("den", "mine")],
    }, [{ ...ALICE, affiliation: "member" }]);
    await w.loadStructure("lobby");

    expect(w.currentSpace.value?.id).toBe("theirs");
    expect(w.canManageChannels.value).toBe(false);
    expect(w.creatableSpaces.value).toEqual([]);
    // The selected room is in someone else's space: nothing of it to manage.
    expect(w.canManageCurrentChannel.value).toBe(false);
    expect(w.canOpenRoomSettings.value).toBe(false);
  });

  test("an account that owns nothing is offered none of it", async () => {
    const w = makeDirectory({
      spaces: [{ id: "theirs", name: "Theirs", role: "member" }],
      rooms: [room("lobby", "theirs")],
    }, [{ ...ALICE, affiliation: "member" }]);
    await w.loadStructure("lobby");

    expect(w.canManageChannels.value).toBe(false);
    expect(w.canOpenRoomSettings.value).toBe(false);
  });

  test("the owner of a room in no space can open its settings and manage its members", async () => {
    const w = makeDirectory({ spaces: [], rooms: [room("loose")] }, [ALICE, BOB]);
    await w.loadStructure("loose");

    expect(w.currentSpace.value).toBeNull();
    expect(w.canManageMembers.value).toBe(true);
    expect(w.canDeleteCurrentChannel.value).toBe(true);
    expect(w.canOpenRoomSettings.value).toBe(true);
    // Owning one loose room is not standing to create rooms on the server.
    expect(w.canManageChannels.value).toBe(false);
  });
});

async function renderDialog(path: string, props: Record<string, unknown>): Promise<string> {
  const { html, teleports } = await renderVueComponentWithTeleports(
    path,
    { open: true, "onUpdate:open": () => undefined, ...props },
    import.meta.url,
  );
  return html + Object.values(teleports).join("");
}

describe("management dialogs", () => {
  test("a failed create shows inside the create dialog, whose button names what it creates", async () => {
    const base = { isSubmitting: false, spaces: [] };
    const roomDialog = await renderDialog("../src/components/modals/CreateChannelDialog.vue", {
      ...base,
      form: { intent: "muc", name: "general", description: "", muc_type: "text" },
      error: "That name is taken.",
    });
    expect(roomDialog).toMatch(/role="alert"[^>]*>That name is taken\.</);
    expect(roomDialog).toContain("Create room");

    const spaceDialog = await renderDialog("../src/components/modals/CreateChannelDialog.vue", {
      ...base,
      form: { intent: "space", name: "Engineering", description: "" },
    });
    expect(spaceDialog).toContain("Create space");
    expect(spaceDialog).not.toContain('role="alert"');
  });

  test("switching between a room and a space keeps the typed name", () => {
    const source = read("../src/components/modals/CreateChannelDialog.vue");
    expect(source).toContain('{ intent: "muc", name: spaceName.value, description: "", muc_type: "text" }');
    expect(source).toContain('{ intent: "space", name: roomForm.value?.name ?? "", description: "" }');
  });

  test("room settings shows a failed save, and why the access settings are missing", async () => {
    const html = await renderDialog("../src/components/modals/EditChannelDialog.vue", {
      channel: { id: "general", name: "General" },
      form: { name: "General", description: "", position: 0 },
      isSubmitting: false,
      spaces: [],
      canMoveChannel: false,
      canDelete: true,
      error: "The server refused the change.",
      accessError: "Couldn't load access settings.",
    });
    expect(html).toMatch(/role="alert"[^>]*>The server refused the change\.</);
    expect(html).toContain("Couldn&#39;t load access settings.");
    expect(html).toContain("Save changes");
    expect(html).toContain("Delete room");
  });

  test("space settings shows a failed save", async () => {
    const html = await renderDialog("../src/components/modals/WaddleSettingsDialog.vue", {
      waddle: { id: "mine", name: "Mine", role: "owner" },
      isOwner: true,
      form: { name: "Mine", description: "", is_public: true },
      isSubmitting: false,
      error: "Only the owner can do that.",
    });
    expect(html).toMatch(/role="alert"[^>]*>Only the owner can do that\.</);
    expect(html).toContain("Save changes");
    expect(html).toContain("Delete space");
  });

  const membersProps = {
    members: [ALICE, BOB],
    inferredMemberJids: new Set<string>(),
    memberState: "ready",
    memberQuery: "",
    newMemberAffiliation: "member",
    searchResults: [],
    isSearching: false,
    canManageMembers: true,
  };

  test("the members dialog shows a failed change and says when a search finds no one", async () => {
    const failed = await renderDialog("../src/components/modals/MemberManagement.vue", { ...membersProps, error: "forbidden" });
    expect(failed).toMatch(/role="alert"[^>]*>forbidden</);
    expect(failed).not.toContain("No accounts found");

    const empty = await renderDialog("../src/components/modals/MemberManagement.vue", { ...membersProps, memberQuery: "zed" });
    expect(empty).toContain("No accounts found");
    const searching = await renderDialog("../src/components/modals/MemberManagement.vue", { ...membersProps, memberQuery: "zed", isSearching: true });
    expect(searching).not.toContain("No accounts found");
  });

  test("owner and banned are confirmed in the members dialog; member and admin apply at once", () => {
    const source = read("../src/components/modals/MemberManagement.vue");
    expect(source).toContain('if (affiliation === "owner" || affiliation === "outcast")');
    expect(source).toContain('@update:model-value="changeAffiliation(member, $event)"');
    expect(source).toContain("<ConfirmDialog");
    // Nobody is added straight in as an owner.
    expect(source).toContain('const addAffiliations: EditableAffiliation[] = ["member", "admin"];');
  });

  test("the shell's dialogs are fed the shared action error and start clean", () => {
    const source = read("../src/components/chat/ChatAppModals.vue");
    expect(source.match(/:error="ui\.actionError\.value"/g)?.length).toBe(4);
    expect(source).toContain("[ui.showCreateChannel, ui.showEditChannel, ui.showWaddleSettings, ui.showMembers]");
    expect(source).toContain(':access-error="waddles.channelAccessError.value"');
    expect(source).not.toContain("Are you sure");
  });
});

describe("deleting a space says what happens to its rooms", () => {
  test("the owner's delete keeps the rooms; the server admin's deletes them and asks for the name", () => {
    const chat = read("../src/components/chat/ChatAppModals.vue");
    expect(chat).toContain("Its rooms are kept and no longer belong to a space.");

    const admin = read("../src/components/admin/SpaceDetailDrawer.vue");
    expect(admin).toContain("Type the space's name to confirm");
    expect(admin).toContain(':disabled="deleting || !deleteNameMatches"');
    expect(admin).toContain("if (!props.xmppClient || !deleteNameMatches.value) return;");
    expect(read("../src/components/admin/AdminLayout.vue")).toContain("Deleting a space also deletes its rooms.");
  });
});

describe("adding a server", () => {
  const section = read("../src/components/modals/RemoteServersSection.vue");
  const dialog = read("../src/components/modals/RemoteCommunitiesDialog.vue");

  test("rooms are joined and left, spaces followed and unfollowed", () => {
    for (const source of [section, dialog]) {
      expect(source).not.toMatch(/>\s*(Add room|Add space|Remove room|Remove space|Forget)\s*</);
    }
    expect(dialog).toContain('"Add a server"');
    // Leave also deletes the bookmark, and is asked first.
    expect(dialog).toContain("props.remote.removeChannel(room.roomJid)");
    expect(dialog).toContain('title="Leave room?"');
  });

  test("Add everything says how much it adds before it does", () => {
    expect(section).toContain("`Join ${plural(everything.rooms, 'room')} and follow ${plural(everything.spaces, 'space')} on ${everything.domain}?`");
    expect(section).toContain(`@click="pending = { kind: 'add-everything' }"`);
  });
});

describe("the empty server's first run", () => {
  test("Home offers the first space to whoever may create it", () => {
    const source = read("../src/components/chat/HomeDashboard.vue");
    expect(source).toContain("waddles.canManageChannels.value && waddles.isEmptyDeployment.value");
    expect(source).toContain('intent: "space-with-muc"');
    expect(source).toContain("Create your first space");
    expect(source).toContain("Browse rooms");
  });
});

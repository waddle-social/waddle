/**
 * Unit tests for the MUC admin/membership module extracted from
 * `BrowserXmppClient` (`src/lib/xmpp/client-muc-admin.ts`):
 * affiliation-based member listing (XEP-0045 §9) including partial
 * failure classification, and the snake_case translation of the admin
 * V2 wrappers — exercised against a fake WASM client.
 */
import { describe, expect, test } from "bun:test";
import {
  MucAdmin,
  RoomMemberListUnavailableError,
  type MucAdminWasmClient,
} from "../src/lib/xmpp/client-muc-admin";
import type { XmppErrorEvent } from "../src/lib/xmpp/types";
import { mentionAutocompleteCandidates, mergeMentionMembers } from "../src/lib/mentions";

function createAdmin(xmpp: MucAdminWasmClient) {
  const errors: XmppErrorEvent[] = [];
  const admin = new MucAdmin({
    requireConnectedXmpp: async () => xmpp,
    roomJidForChannel: (channelId, roomJid) => roomJid ?? `${channelId}@muc.example.com`,
    emitError: (event) => errors.push(event),
  });
  return { admin, errors };
}

describe("MucAdmin.listRoomMembers", () => {
  test("aggregates members across all four affiliation queries", async () => {
    const queried: string[] = [];
    const { admin, errors } = createAdmin({
      list_room_members: async (_roomJid, affiliation) => {
        queried.push(affiliation);
        return affiliation === "owner"
          ? [{ jid: "alice@example.com" }]
          : affiliation === "member"
            ? [{ jid: "bob@example.com" }]
            : [];
      },
    });

    const members = await admin.listRoomMembers("general");

    expect(queried).toEqual(["owner", "admin", "member", "outcast"]);
    expect(members).toEqual([
      { jid: "alice@example.com", username: "alice", affiliation: "owner", joined_at: "" },
      { jid: "bob@example.com", username: "bob", affiliation: "member", joined_at: "" },
    ]);
    expect(errors).toEqual([]);
  });

  test("labels a member by the nick the room reports, so equal localparts never collide", async () => {
    // The room seats another domain's account under its bare JID and
    // reports that nick even while the account is away.
    const { admin } = createAdmin({
      list_room_members: async (_roomJid, affiliation) =>
        affiliation === "member"
          ? [{ jid: "bob@example.com" }, { jid: "bob@rawkode.chat", nick: "bob@rawkode.chat" }]
          : [],
    });

    const members = await admin.listRoomMembers("general");

    expect(members.map((member) => member.username)).toEqual(["bob", "bob@rawkode.chat"]);
    const candidates = mentionAutocompleteCandidates(members);
    expect(candidates.filter((candidate) => candidate.kind === "member").map((candidate) => candidate.jid))
      .toEqual(["bob@example.com", "bob@rawkode.chat"]);
    const { authorJidByNick } = mergeMentionMembers({ members, roomPresence: {}, memberJidsByNick: {} });
    expect(authorJidByNick).toEqual({ bob: "bob@example.com", "bob@rawkode.chat": "bob@rawkode.chat" });
  });

  test("partial failures surface recoverable member-query errors but keep the successful rows", async () => {
    const { admin, errors } = createAdmin({
      list_room_members: async (_roomJid, affiliation) => {
        if (affiliation === "outcast") throw { condition: "forbidden" };
        return affiliation === "member" ? [{ jid: "bob@example.com" }] : [];
      },
    });

    const members = await admin.listRoomMembers("general");

    expect(members.map((member) => member.jid)).toEqual(["bob@example.com"]);
    expect(errors).toHaveLength(1);
    expect(errors[0].kind).toBe("member-query");
    expect(errors[0].recoverable).toBe(true);
    expect(errors[0].condition).toBe("forbidden");
  });

  test("structured Error rejections from the wasm bridge surface condition and errorType", async () => {
    const rejection = Object.assign(
      new Error("server returned a stanza error: cancel: item-not-found"),
      { condition: "item-not-found", errorType: "cancel", text: "no such room" },
    );
    const { admin, errors } = createAdmin({
      list_room_members: async (_roomJid, affiliation) => {
        if (affiliation === "owner") throw rejection;
        return affiliation === "member" ? [{ jid: "bob@example.com" }] : [];
      },
    });

    const members = await admin.listRoomMembers("general");

    expect(members.map((member) => member.jid)).toEqual(["bob@example.com"]);
    expect(errors).toHaveLength(1);
    expect(errors[0].condition).toBe("item-not-found");
    expect(errors[0].errorType).toBe("cancel");
    expect(errors[0].errorText).toBeUndefined();
  });

  test("throws RoomMemberListUnavailableError when every affiliation query fails", async () => {
    const { admin } = createAdmin({
      list_room_members: async () => {
        throw { error: { condition: "service-unavailable" } };
      },
    });

    await expect(admin.listRoomMembers("general")).rejects.toBeInstanceOf(RoomMemberListUnavailableError);
  });
});

describe("MucAdmin.administersRoom", () => {
  const ROOM = "planning@muc.example.com";
  const refused = () =>
    Object.assign(new Error("server returned a stanza error: auth: forbidden"), { condition: "forbidden", errorType: "auth" });

  test("an account the room refuses its owner list still finds itself on the admin list", async () => {
    const { admin } = createAdmin({
      list_room_members: async (_roomJid, affiliation) => {
        if (affiliation === "owner") throw refused();
        return affiliation === "admin" ? [{ jid: "ana@example.com" }] : [];
      },
    });

    expect(await admin.administersRoom(ROOM, "ana@example.com/web")).toBe(true);
  });

  test("an account refused both lists administers nothing", async () => {
    const { admin } = createAdmin({
      list_room_members: async () => {
        throw refused();
      },
    });

    expect(await admin.administersRoom(ROOM, "ana@example.com/web")).toBe(false);
  });

  test("a room that fails rather than refuses rejects, so the caller can ask again", async () => {
    const broken = Object.assign(new Error("server returned a stanza error: wait: internal-server-error"), {
      condition: "internal-server-error",
      errorType: "wait",
    });
    const { admin } = createAdmin({
      list_room_members: async () => {
        throw broken;
      },
    });

    await expect(admin.administersRoom(ROOM, "ana@example.com/web")).rejects.toBe(broken);
  });

  test("a failure that is not the room's answer rejects, so the caller can ask again", async () => {
    const { admin } = createAdmin({
      list_room_members: async () => {
        throw new Error("disconnected");
      },
    });

    await expect(admin.administersRoom(ROOM, "ana@example.com/web")).rejects.toThrow("disconnected");
  });
});

describe("MucAdmin.listRoomBots", () => {
  test("lists the server-declared bots by JID and name, falling back to the localpart", async () => {
    const rooms: string[] = [];
    const { admin } = createAdmin({
      list_room_bots: async (roomJid) => {
        rooms.push(roomJid);
        return [{ jid: "helper@extensions.example.com", name: "Helper" }, { jid: "quiet@extensions.example.com", name: null }, { jid: "" }];
      },
    });

    expect(await admin.listRoomBots("general")).toEqual([
      { jid: "helper@extensions.example.com", name: "Helper" },
      { jid: "quiet@extensions.example.com", name: "quiet" },
    ]);
    await admin.listRoomBots("general", { roomJid: "room-123@conference.example.net" });
    expect(rooms).toEqual(["general@muc.example.com", "room-123@conference.example.net"]);
  });

  test("an empty answer is no bots, and a missing binding rejects", async () => {
    expect(await createAdmin({ list_room_bots: async () => null }).admin.listRoomBots("general")).toEqual([]);
    await expect(createAdmin({}).admin.listRoomBots("general")).rejects.toThrow("missing list_room_bots");
  });
});

describe("MucAdmin admin V2 wrappers", () => {
  test("adminSpacesList passes snake_case args verbatim to the wasm binding", async () => {
    const calls: unknown[] = [];
    const { admin } = createAdmin({
      admin_spaces_list: async (args) => {
        calls.push(args);
        return { entries: [], next_cursor: null };
      },
    });

    await admin.adminSpacesList({ prefix: "dev", pageSize: 10, afterCursor: "c1" });

    expect(calls).toEqual([{ tenant_domain: null, prefix: "dev", page_size: 10, after_cursor: "c1" }]);
  });

  test("missing bindings reject with an explicit error instead of silently no-oping", async () => {
    const { admin } = createAdmin({});
    await expect(admin.adminChannelsKick({ channelJid: "general@muc.example.com", occupantJid: "general@muc.example.com/mallory" }))
      .rejects.toThrow("admin_channels_kick binding missing");
  });
});

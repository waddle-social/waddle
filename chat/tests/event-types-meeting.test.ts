import { describe, expect, test } from "bun:test";
import {
  eventFromWasm,
  eventInputFromMaster,
  eventInputToWasm,
  groupEventsWithRsvps,
  type CommunityEvent,
} from "../src/lib/xmpp/event-types";
import { PubsubManager } from "../src/lib/xmpp/client-pubsub";

const ROOM = "event-1@muc.example.com";
const START = Date.UTC(2026, 2, 2, 10, 0);
const at = (ms: number) => ({ kind: "date-time" as const, ms });

describe("an event's private meeting room across the wasm boundary", () => {
  test("the stored marker, room and invitations are read", () => {
    const event = eventFromWasm({
      id: "e",
      uid: "e",
      summary: "Offsite",
      workspace_room: ROOM,
      dedicated_room: true,
      attendees: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
    });
    expect(event.dedicatedRoom).toBe(true);
    expect(event.workspaceRoom).toBe(ROOM);
    expect(event.invited).toEqual([{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }]);
  });

  test("an event without the marker has none", () => {
    const event = eventFromWasm({ id: "e", uid: "e", summary: "Offsite", dedicated_room: false });
    expect(event.dedicatedRoom).toBeUndefined();
    expect(event.invited).toBeUndefined();
  });

  test("the request and the invitations are written; a reply is not", () => {
    expect(eventInputToWasm({
      summary: "Offsite",
      dedicatedRoom: true,
      invited: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION", role: "REQ-PARTICIPANT", rsvp: true }],
    })).toEqual({
      summary: "Offsite",
      dedicated_room: true,
      attendees: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION", role: "REQ-PARTICIPANT", rsvp: true }],
    });
    expect(eventInputToWasm({ summary: "Plain" })).toEqual({ summary: "Plain" });
  });

  test("replies folded into an event never become invitations", () => {
    const master = eventFromWasm({
      id: "e",
      uid: "e",
      summary: "Offsite",
      dedicated_room: true,
      attendees: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
    });
    const reply = eventFromWasm({
      id: "e-rsvp-carol",
      uid: "e",
      summary: "",
      attendees: [{ uri: "xmpp:carol@example.com", partstat: "ACCEPTED" }],
    });
    const [merged] = groupEventsWithRsvps([master, reply]);
    expect(merged?.attendees?.map((attendee) => attendee.uri)).toEqual(["xmpp:bob@example.com", "xmpp:carol@example.com"]);
    expect(merged?.invited).toEqual([{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }]);
    expect(eventInputFromMaster(merged!).invited).toEqual([{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }]);
  });

  test("an event is published again as it is stored", () => {
    const master: CommunityEvent = {
      id: "e",
      uid: "e",
      summary: "Offsite",
      description: "Bring a laptop.",
      location: "Oslo",
      organizer: "xmpp:ada@example.com",
      workspaceRoom: ROOM,
      dedicatedRoom: true,
      dtstart: at(START),
      dtend: at(START + 3_600_000),
      rrule: { freq: "WEEKLY", byDay: ["MO"], count: 4 },
      exdates: [at(START + 7 * 86_400_000)],
      invited: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
      attendees: [{ uri: "xmpp:carol@example.com", partstat: "ACCEPTED" }],
      author: "ada@example.com",
    };
    expect(eventInputFromMaster(master)).toEqual({
      summary: "Offsite",
      description: "Bring a laptop.",
      location: "Oslo",
      organizer: "xmpp:ada@example.com",
      workspaceRoom: ROOM,
      dedicatedRoom: true,
      dtstart: at(START),
      dtend: at(START + 3_600_000),
      rrule: { freq: "WEEKLY", byDay: ["MO"], count: 4 },
      exdates: [at(START + 7 * 86_400_000)],
      invited: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
    });
    expect(eventInputFromMaster({ id: "p", uid: "p", summary: "Plain" })).toEqual({ summary: "Plain" });
  });

  test("an edit and a cancelled date send the marker, the room and the invitations", async () => {
    const publishItem = async (_jid: string, _id: string, _item: unknown) => ({ id: "e", uid: "e", summary: "Offsite", dedicated_room: true, workspace_room: ROOM });
    const calls: unknown[][] = [];
    const manager = new PubsubManager({
      sessionJid: () => "ada@example.com",
      requireConnectedXmpp: async () => ({
        xcal_publish_item: (...args: [string, string, unknown]) => { calls.push(args); return publishItem(...args); },
      }),
    });
    const result = await manager.updateCommunityEvent("community.example.com", "e", {
      summary: "Offsite",
      workspaceRoom: ROOM,
      dedicatedRoom: true,
      invited: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
      exdates: [at(START)],
    });
    expect(calls[0]?.[2]).toEqual({
      master: {
        summary: "Offsite",
        workspace_room: ROOM,
        dedicated_room: true,
        attendees: [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }],
      },
      overrides: [],
      exdates: [at(START)],
    });
    expect(result.dedicatedRoom).toBe(true);
    expect(result.workspaceRoom).toBe(ROOM);
  });
});

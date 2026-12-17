import { describe, expect, test } from "bun:test";
import { applyDiscoInfoToChannel, archivedFromDiscoFields } from "../src/lib/xmpp/discovery";
import type { DiscoInfoData, DiscoveredChannel } from "../src/lib/xmpp/types";

const FIELD = "{urn:waddle:roomconfig}archived";

describe("archivedFromDiscoFields", () => {
  test("1 is archived", () => {
    expect(archivedFromDiscoFields(new Map([[FIELD, "1"]]))).toBe(true);
    expect(archivedFromDiscoFields(new Map([[FIELD, "true"]]))).toBe(true);
  });

  test("0, anything else and no field are not", () => {
    expect(archivedFromDiscoFields(new Map([[FIELD, "0"]]))).toBe(false);
    expect(archivedFromDiscoFields(new Map([[FIELD, "yes"]]))).toBe(false);
    expect(archivedFromDiscoFields(new Map())).toBe(false);
  });
});

describe("applyDiscoInfoToChannel archived", () => {
  const room: DiscoveredChannel = {
    id: "event-1",
    name: "Planning",
    jid: "event-1@muc.example.net",
    channelType: "text",
    position: 0,
  };

  function info(archived: string | null): DiscoInfoData {
    return {
      features: ["http://jabber.org/protocol/muc", "urn:waddle:meeting:0"],
      identities: [{ category: "conference", type: "text", name: "Planning" }],
      fields: new Map([
        ["FORM_TYPE", "urn:waddle:room:0"],
        ...(archived === null ? [] : [[FIELD, archived] as [string, string]]),
      ]),
    };
  }

  test("an archived meeting room is marked", () => {
    expect(applyDiscoInfoToChannel(room, info("1")).archived).toBe(true);
  });

  test("an open meeting room and any other room are not", () => {
    expect(applyDiscoInfoToChannel(room, info("0")).archived).toBeUndefined();
    expect(applyDiscoInfoToChannel(room, info(null)).archived).toBeUndefined();
  });
});

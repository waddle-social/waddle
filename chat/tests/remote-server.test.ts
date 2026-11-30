import { describe, expect, test } from "bun:test";
import { browseServer, chooseServices, discoverServerServices, spaceRoomChange } from "../src/lib/xmpp/remote-server";
import { serverDomainForHost } from "../src/lib/xmpp/remote-address";
import type { DiscoInfo } from "../src/lib/xmpp/remote-community";
import type { PubsubEvent } from "../src/lib/xmpp/client-events";
import { discoInfoXml, discoItemsXml, pubsubItemsXml, withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";

function withXml(run: () => Promise<void>): Promise<void> {
  return withFakeDomParser(() => withFakeXmlDocument(run));
}

function info(identity: { category: string; type: string }, features: string[] = []): DiscoInfo {
  return { identities: [{ ...identity, name: null }], features: new Set(features), forms: new Map() };
}

const NS_MUC = "http://jabber.org/protocol/muc";
const NS_PUBSUB = "http://jabber.org/protocol/pubsub";
const SPACES_FORM = {
  FORM_TYPE: "http://jabber.org/protocol/pubsub#meta-data",
  "pubsub#type": "urn:xmpp:spaces:0",
};

/** A server `remote.test` with MUC and Spaces services and one stray component. */
function fakeServer(options: { failSpace?: string; noSpaces?: boolean } = {}) {
  const sent: string[] = [];
  const agent = {
    async send_raw_iq(xml: string): Promise<string> {
      sent.push(xml);
      const to = /\bto="([^"]+)"/.exec(xml)?.[1] ?? "";
      const node = /\bnode="([^"]+)"/.exec(xml)?.[1];
      if (xml.includes("disco#items")) {
        if (to === "remote.test") {
          return discoItemsXml([
            { jid: "muc.remote.test" },
            ...(options.noSpaces ? [] : [{ jid: "spaces.remote.test" }]),
            { jid: "proxy.remote.test" },
          ]);
        }
        if (to === "spaces.remote.test") {
          return discoItemsXml([
            { jid: "spaces.remote.test", node: "eng", name: "Engineering" },
            { jid: "spaces.remote.test", node: "scratch" },
          ]);
        }
        if (to === "muc.remote.test") {
          return discoItemsXml([
            { jid: "alpha@muc.remote.test", name: "Alpha" },
            { jid: "beta@muc.remote.test", name: "Beta" },
            { jid: "loose@muc.remote.test", name: "Loose" },
          ]);
        }
      }
      if (xml.includes("disco#info")) {
        if (to === "muc.remote.test") {
          return discoInfoXml({ identities: [{ category: "conference", type: "text" }], features: [NS_MUC] });
        }
        if (to === "spaces.remote.test" && !node) {
          return discoInfoXml({ identities: [{ category: "pubsub", type: "service" }], features: [NS_PUBSUB] });
        }
        if (to === "spaces.remote.test" && node === "eng") {
          return discoInfoXml({
            identities: [{ category: "pubsub", type: "leaf" }],
            fields: { ...SPACES_FORM, "pubsub#title": "Engineering", "pubsub#description": "Builders" },
          });
        }
        if (to === "spaces.remote.test" && node === "scratch") {
          return discoInfoXml({ identities: [{ category: "pubsub", type: "leaf" }], fields: { FORM_TYPE: SPACES_FORM.FORM_TYPE, "pubsub#type": "other" } });
        }
        throw Object.assign(new Error("service-unavailable"), { condition: "service-unavailable", errorType: "cancel" });
      }
      if (xml.includes("<items ") && node === "eng") {
        if (options.failSpace === "eng") throw Object.assign(new Error("timeout"), { condition: "remote-server-timeout", errorType: "wait" });
        return pubsubItemsXml([
          { id: "alpha@muc.remote.test", name: "Alpha" },
          { id: "beta@muc.remote.test", name: "Beta" },
          { id: "far@muc.elsewhere.test", name: "Far" },
        ]);
      }
      return '<iq type="result"/>';
    },
  };
  return { agent, sent };
}

describe("a server's services", () => {
  test("the Spaces service is the one advertising Spaces, then spaces.*, then any PubSub service", () => {
    const pubsub = info({ category: "pubsub", type: "service" }, [NS_PUBSUB]);
    expect(chooseServices("remote.test", [
      { jid: "pubsub.remote.test", info: pubsub },
      { jid: "spaces.remote.test", info: pubsub },
    ]).spacesService).toBe("spaces.remote.test");
    expect(chooseServices("remote.test", [
      { jid: "pubsub.remote.test", info: pubsub },
      { jid: "x.remote.test", info: info({ category: "pubsub", type: "service" }, [NS_PUBSUB, "urn:xmpp:spaces:0"]) },
    ]).spacesService).toBe("x.remote.test");
    expect(chooseServices("remote.test", [{ jid: "pubsub.remote.test", info: pubsub }]).spacesService).toBe("pubsub.remote.test");
  });

  test("the MUC service is the one that says it is a conference service", () => {
    expect(chooseServices("remote.test", [
      { jid: "proxy.remote.test", info: info({ category: "proxy", type: "bytestreams" }) },
      { jid: "chat.remote.test", info: info({ category: "conference", type: "text" }, [NS_MUC]) },
    ])).toEqual({ domain: "remote.test", mucService: "chat.remote.test", spacesService: null });
  });

  test("services are found by disco on the domain, and components that fail to answer are skipped", async () => {
    await withXml(async () => {
      const { agent } = fakeServer();
      expect(await discoverServerServices(agent, "Remote.Test.")).toEqual({
        domain: "remote.test",
        mucService: "muc.remote.test",
        spacesService: "spaces.remote.test",
      });
    });
  });

  test("service labels are removed to find the server a host belongs to", () => {
    expect(serverDomainForHost("muc.waddle.social")).toBe("waddle.social");
    expect(serverDomainForHost("spaces.waddle.social")).toBe("waddle.social");
    expect(serverDomainForHost("chat.example.org")).toBe("chat.example.org");
    expect(serverDomainForHost("muc.org")).toBe("muc.org");
  });
});

describe("browsing a server", () => {
  test("lists Spaces with their rooms, and public rooms that are in no Space", async () => {
    await withXml(async () => {
      const { agent } = fakeServer();
      const listing = await browseServer(agent, "remote.test");
      expect(listing.spaces).toEqual([{
        serviceJid: "spaces.remote.test",
        node: "eng",
        title: "Engineering",
        description: "Builders",
        rooms: [
          { roomJid: "alpha@muc.remote.test", name: "Alpha", hosted: true },
          { roomJid: "beta@muc.remote.test", name: "Beta", hosted: true },
          { roomJid: "far@muc.elsewhere.test", name: "Far", hosted: false },
        ],
      }]);
      expect(listing.looseRooms).toEqual([{ roomJid: "loose@muc.remote.test", name: "Loose", hosted: true }]);
    });
  });

  test("a Space whose rooms cannot be read is still offered, without rooms", async () => {
    await withXml(async () => {
      const { agent } = fakeServer({ failSpace: "eng" });
      const listing = await browseServer(agent, "remote.test");
      expect(listing.spaces.map((space) => [space.node, space.rooms])).toEqual([["eng", null]]);
    });
  });

  test("a server without a Spaces service lists only its rooms", async () => {
    await withXml(async () => {
      const { agent } = fakeServer({ noSpaces: true });
      const listing = await browseServer(agent, "remote.test");
      expect(listing.spacesService).toBeNull();
      expect(listing.spaces).toEqual([]);
      expect(listing.looseRooms.map((room) => room.roomJid)).toEqual([
        "alpha@muc.remote.test",
        "beta@muc.remote.test",
        "loose@muc.remote.test",
      ]);
    });
  });
});

describe("a Space's notifications", () => {
  const conference = (name: string) => ({ kind: "opaque" as const, xml: `<conference xmlns="urn:xmpp:bookmarks:1" name="${name}"/>` });

  test("added or renamed rooms and retracted rooms are read from the items", async () => {
    await withXml(async () => {
      const event = {
        from: "Spaces.Remote.Test/pubsub",
        node: "eng",
        items: [
          { id: "New@muc.remote.test", payload: conference("New") },
          { id: "gone@muc.remote.test", retracted: true, payload: { kind: "empty" } },
          { id: "urn:xmpp:spaces:avatar:metadata:0", payload: { kind: "opaque", xml: "<metadata xmlns='urn:xmpp:avatar:metadata'/>" } },
        ],
      } as PubsubEvent;
      expect(spaceRoomChange(event)).toEqual({
        serviceJid: "spaces.remote.test",
        node: "eng",
        upserts: [{ roomJid: "new@muc.remote.test", name: "New" }],
        retracts: ["gone@muc.remote.test"],
      });
    });
  });

  test("an event with no sender or no room item is no change", async () => {
    await withXml(async () => {
      expect(spaceRoomChange({ node: "eng", items: [{ id: "a@muc.remote.test", payload: conference("A") }] } as PubsubEvent)).toBeNull();
      expect(spaceRoomChange({ from: "spaces.remote.test", node: "eng", items: [] } as PubsubEvent)).toBeNull();
    });
  });
});

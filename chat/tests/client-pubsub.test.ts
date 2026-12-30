/**
 * Unit tests for the PubSub/PEP module extracted from
 * `BrowserXmppClient` (`src/lib/xmpp/client-pubsub.ts`): story
 * reaction XML parsing, XEP-0060 publish/retract IQ generation for
 * story reactions, and the typed-outcome contract of the XEP-0492
 * notification-mode wrappers — all against a fake WASM client.
 */
import { describe, expect, test } from "bun:test";
import {
  PubsubManager,
  parseStoryReactionItems,
  parseStoryReactionSummary,
  type PubsubWasmClient,
} from "../src/lib/xmpp/client-pubsub";
import { withFakeDomParser } from "./helpers/disco-xml";

const SELF = "alice@example.com";

function createManager(xmpp: PubsubWasmClient, supportsPublishOptions = true) {
  return new PubsubManager({
    supportsPublishOptions: async () => supportsPublishOptions,
    sessionJid: () => SELF,
    requireConnectedXmpp: async () => xmpp,
  });
}

describe("story reaction XML parsing", () => {
  test("parseStoryReactionItems reads per-reactor emoji lists", async () => {
    await withFakeDomParser(async () => {
      const xml = `<iq type="result"><pubsub xmlns="http://jabber.org/protocol/pubsub"><items node="urn:waddle:stories:attachments:s1"><item id="bob@example.com"><attachments xmlns="urn:xmpp:pubsub-attachments:1"><reactions><reaction>👍</reaction><reaction>🎉</reaction></reactions></attachments></item></items></pubsub></iq>`;

      const items = parseStoryReactionItems(xml);

      expect(items).toHaveLength(1);
      expect(items[0].jid).toBe("bob@example.com");
      expect(items[0].emojis).toEqual(["👍", "🎉"]);
    });
  });

  test("parseStoryReactionSummary reads per-emoji counts and the noticed count", async () => {
    await withFakeDomParser(async () => {
      const xml = `<message><event xmlns="http://jabber.org/protocol/pubsub#event"><summary xmlns="urn:xmpp:pubsub-attachments:summary:1"><reactions><reaction count="3">👍</reaction></reactions><noticed count="7"/></summary></event></message>`;

      const summary = parseStoryReactionSummary(xml);

      expect(summary.counts).toEqual({ "👍": 3 });
      expect(summary.noticedCount).toBe(7);
    });
  });

  test("both parsers degrade to empty results without a DOMParser", () => {
    expect(parseStoryReactionItems("<iq/>")).toEqual([]);
    expect(parseStoryReactionSummary("<iq/>")).toEqual({ counts: {}, reactors: {}, mine: [] });
  });
});

describe("PubsubManager story reactions", () => {
  test("publishStoryReactions publishes an item keyed by our bare JID", async () => {
    const iqs: string[] = [];
    const manager = createManager({
      send_raw_iq: async (xml) => {
        iqs.push(xml);
        return "<iq type='result'/>";
      },
    });

    await manager.publishStoryReactions("bob@example.com", "s1", ["👍"]);

    expect(iqs).toHaveLength(1);
    expect(iqs[0]).toContain("<publish");
    expect(iqs[0]).toContain('item id="alice@example.com"');
    expect(iqs[0]).toContain("<reaction>👍</reaction>");
  });

  test("publishing an empty reaction set retracts the item instead", async () => {
    const iqs: string[] = [];
    const manager = createManager({
      send_raw_iq: async (xml) => {
        iqs.push(xml);
        return "<iq type='result'/>";
      },
    });

    await manager.publishStoryReactions("bob@example.com", "s1", []);

    expect(iqs).toHaveLength(1);
    expect(iqs[0]).toContain("<retract");
    expect(iqs[0]).not.toContain("<publish");
  });
});

describe("PubsubManager XEP-0492 notification modes", () => {
  test("setRoomNotificationMode maps a missing binding and a thrown error to the typed error outcome", async () => {
    const withoutBinding = createManager({});
    expect(await withoutBinding.setRoomNotificationMode({ roomJid: "general@muc.example.com", mode: "never" }))
      .toEqual({ kind: "error" });

    const throwing = createManager({
      set_room_notification_mode: async () => {
        throw new Error("transport dropped");
      },
    });
    expect(await throwing.setRoomNotificationMode({ roomJid: "general@muc.example.com", mode: "never" }))
      .toEqual({ kind: "error" });
  });

  test("fetchUserBookmarks resolves empty on failure instead of rejecting", async () => {
    const manager = createManager({
      fetch_user_bookmarks: async () => {
        throw new Error("not ready");
      },
    });
    expect(await manager.fetchUserBookmarks()).toEqual([]);
  });
});

describe("private PEP data and publish-options (XEP-0223)", () => {
  test("story read state and the status preference are not published to a server without publish-options", async () => {
    const published: string[] = [];
    const manager = createManager({
      story_reads_publish: async () => { published.push("story-reads"); return { entries: [] }; },
      status_preference_publish: async () => { published.push("status-preference"); },
    } as unknown as PubsubWasmClient, false);

    await expect(manager.publishStoryReads({ entries: [] } as never)).rejects.toThrow(/publish-options/);
    await expect(manager.publishStatusPreference({ mode: "automatic" } as never)).rejects.toThrow(/publish-options/);
    expect(published).toEqual([]);
  });

  test("they are published when the server advertises it", async () => {
    const published: string[] = [];
    const manager = createManager({
      story_reads_publish: async () => { published.push("story-reads"); return { entries: [] }; },
      status_preference_publish: async () => { published.push("status-preference"); },
    } as unknown as PubsubWasmClient, true);

    await manager.publishStatusPreference({ mode: "automatic" } as never);
    await manager.publishStoryReads({ entries: [] });
    expect(published).toEqual(["status-preference", "story-reads"]);
  });
});

describe("private bookmarks and publish-options (XEP-0223)", () => {
  const outcomeBinding = async () => ({ kind: "ok" });

  test("room, membership and DM bookmark writes are refused as an error outcome, never sent", async () => {
    const sent: string[] = [];
    const manager = createManager({
      set_room_notification_mode: async () => { sent.push("room"); return { kind: "ok" }; },
      set_room_membership: async () => { sent.push("membership"); return { kind: "ok" }; },
      set_dm_notification_mode: async () => { sent.push("dm"); return { kind: "ok" }; },
    } as unknown as PubsubWasmClient, false);

    expect(await manager.setRoomNotificationMode({ roomJid: "r@c.test", mode: "always" })).toEqual({ kind: "error" });
    expect(await manager.setRoomMembership({ roomJid: "r@c.test", membership: "left" as never })).toEqual({ kind: "error" });
    expect(await manager.setDmNotificationMode({ dmJid: "b@example.com", mode: "never", richPayloadOptIn: false })).toEqual({ kind: "error" });
    expect(sent).toEqual([]);
  });

  test("they are sent when the server advertises publish-options", async () => {
    const manager = createManager({
      set_room_notification_mode: outcomeBinding,
      set_room_membership: outcomeBinding,
      set_dm_notification_mode: outcomeBinding,
    } as unknown as PubsubWasmClient, true);

    expect(await manager.setRoomNotificationMode({ roomJid: "r@c.test", mode: "always" })).toEqual({ kind: "ok" });
    expect(await manager.setDmNotificationMode({ dmJid: "b@example.com", mode: "never", richPayloadOptIn: false })).toEqual({ kind: "ok" });
  });
});

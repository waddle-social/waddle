import { describe, expect, test } from "bun:test";
import { channelRoute } from "../src/router/routes/channel";
import { resolveChannelBySlug } from "../src/shell/route-helpers";
import type { ChannelSummary } from "../src/lib/chat-types";

const baseChannel = { id: "room-id-1", name: "general" } as ChannelSummary;

describe("resolveChannelBySlug", () => {
  test("matches by id, not by display name", () => {
    const channels = [
      { ...baseChannel, id: "space-a-general", name: "general" },
      { ...baseChannel, id: "space-b-general", name: "general" },
    ];
    expect(resolveChannelBySlug("space-b-general", channels)?.id).toBe("space-b-general");
    expect(resolveChannelBySlug("general", channels)).toBeUndefined();
  });

  test("a push click's room-JID route opens the home or the remote room it names", () => {
    // The service worker routes every room by its full bare JID
    // (`/r/<encoded JID>`), since it cannot tell the home MUC service
    // from another server's. Two rooms share the localpart `general`.
    const channels = [
      { ...baseChannel, id: "general", jid: "general@muc.rawkode.chat" },
      { ...baseChannel, id: "general@muc.waddle.social", jid: "general@muc.waddle.social" },
    ];
    for (const jid of ["general@muc.rawkode.chat", "general@muc.waddle.social"]) {
      const match = channelRoute.tryParse(`/r/${encodeURIComponent(jid)}`, "");
      expect(resolveChannelBySlug(match!.params.channelId, channels)?.jid).toBe(jid);
    }
  });
});

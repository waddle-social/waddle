import { describe, expect, test } from "bun:test";
import type { TimelineMessage } from "../src/lib/chat-ui";
import { remoteMediaSource } from "../src/lib/remote-media";

const HOME = { accountDomain: "home.test", mucService: "muc.home.test", spacesService: "spaces.home.test" };

function message(partial: Partial<TimelineMessage>): TimelineMessage {
  return {
    id: "m1",
    author: "bob",
    body: "https://images.example/cat.png",
    createdAt: "2026-11-17T10:00:00Z",
    createdAtSource: "archive",
    isSelf: false,
    ...partial,
  } as TimelineMessage;
}

describe("media from other servers", () => {
  test("anything posted in a room loads, remote or not, whoever sent it", () => {
    expect(remoteMediaSource(message({ authorOccupantJid: "dev@chat.remote.test/bob" }), HOME)).toBeNull();
    expect(remoteMediaSource(message({
      authorOccupantJid: "dev@chat.remote.test/carol",
      authorRealJid: "carol@remote.test",
    }), HOME)).toBeNull();
    expect(remoteMediaSource(message({ authorOccupantJid: "dev@chat.remote.test/bob" }), { ...HOME, mucService: null })).toBeNull();
  });

  test("a direct message from an account on another domain waits", () => {
    expect(remoteMediaSource(message({ authorJid: "bob@remote.test", stanzaIdBy: "alice@home.test" }), HOME)).toBe("remote.test");
    expect(remoteMediaSource(message({ authorJid: "bob@home.test" }), HOME)).toBeNull();
    expect(remoteMediaSource(message({ authorJid: "bob@remote.test", isSelf: true }), HOME)).toBeNull();
  });

  test("a thumbnail cannot silently add another host to a room message", () => {
    const thumbnail = { url: "https://files.test/thumb", disposition: "inline" as const };
    const sharedFiles = [{ url: "https://files.test/original", disposition: "inline" as const, thumbnail }];
    const post = message({ authorOccupantJid: "room@home.test/bob", sharedFiles });
    expect(remoteMediaSource(post, HOME)).toBeNull();
    thumbnail.url = "https://other.test/thumb";
    expect(remoteMediaSource(post, HOME)).toBe("other.test");
  });

  test("a sender on a home component loads", () => {
    const home = { ...HOME, components: ["extensions.home.test"] };
    expect(remoteMediaSource(message({ authorJid: "plugin@extensions.home.test" }), home)).toBeNull();
    expect(remoteMediaSource(message({ authorJid: "bot@spaces.home.test" }), HOME)).toBeNull();
    expect(remoteMediaSource(message({ authorJid: "plugin@extensions.remote.test" }), home)).toBe("extensions.remote.test");
  });
});

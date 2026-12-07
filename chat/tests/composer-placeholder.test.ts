import { describe, expect, test } from "bun:test";
import { composerPlaceholder } from "../src/components/chat/composer-placeholder";

const base = { slowModeCooldown: 0, needsForumTitle: false, isForumChannel: false, channelName: "Announcements" };

describe("composerPlaceholder", () => {
  test("a user without voice is told why they cannot post", () => {
    expect(composerPlaceholder({ ...base, noVoice: true })).toBe("Only moderators can post in this room");
  });

  test("defaults to the channel name", () => {
    expect(composerPlaceholder(base)).toBe("Message #Announcements");
  });
});

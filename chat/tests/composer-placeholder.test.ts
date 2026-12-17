import { describe, expect, test } from "bun:test";
import { composerPlaceholder } from "../src/components/chat/composer-placeholder";

const base = { slowModeCooldown: 0, needsForumTitle: false, isForumChannel: false, channelName: "Announcements" };

describe("composerPlaceholder", () => {
  test("a user without voice is told why they cannot post", () => {
    expect(composerPlaceholder({ ...base, noVoice: true })).toBe("Only moderators can post in this room");
  });

  test("an archived room says it is closed, before anything else", () => {
    expect(composerPlaceholder({ ...base, archived: true, noVoice: true }))
      .toBe("This room is archived. You can read it, but nothing new can be added.");
  });

  test("defaults to the channel name", () => {
    expect(composerPlaceholder(base)).toBe("Message #Announcements");
  });
});

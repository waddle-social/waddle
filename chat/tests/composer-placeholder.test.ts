import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { composerPlaceholder, roomWriteState } from "../src/components/chat/composer-placeholder";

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

describe("roomWriteState", () => {
  test("an archived room is closed to everyone, with or without voice", () => {
    expect(roomWriteState({ isDm: false, channelArchived: true, noVoice: false })).toEqual({ archived: true, closed: true });
  });

  test("a room the user has no voice in is closed, not archived", () => {
    expect(roomWriteState({ isDm: false, channelArchived: false, noVoice: true })).toEqual({ archived: false, closed: true });
  });

  test("an open room, and any direct message, take messages", () => {
    expect(roomWriteState({ isDm: false, channelArchived: undefined, noVoice: false })).toEqual({ archived: false, closed: false });
    expect(roomWriteState({ isDm: true, channelArchived: true, noVoice: false })).toEqual({ archived: false, closed: false });
  });
});

describe("an archived room's composers", () => {
  const read = (path: string) => readFileSync(new URL(`../src/components/chat/${path}`, import.meta.url), "utf8");
  /** The opening tags of `component` in a template. */
  const tags = (source: string, component: string) => source.match(new RegExp(`<${component}\\b[^>]*>`, "g")) ?? [];

  test("the room's composers are disabled and say why", () => {
    const source = read("ContentArea.vue");
    expect(source).toContain("roomWriteState({ isDm: !!props.dmPeer, channelArchived: props.channel?.archived, noVoice: roomNoVoice.value })");
    const composers = tags(source, "MessageComposer");
    expect(composers.length).toBeGreaterThan(0);
    for (const composer of composers) expect(composer).toContain("|| roomClosedToUser\"");
    // The main and the forum composer carry the reason; the third edits in place.
    expect(composers.filter((composer) => composer.includes(':archived="roomArchived"'))).toHaveLength(2);
  });

  test("the thread's composers are disabled and say why", () => {
    const shell = read("ChatReadyShell.vue");
    expect(shell).toContain("channelArchived: waddles.currentChannel.value?.archived");
    expect(shell).toContain(':no-voice="threadWrite.closed"');
    expect(shell).toContain(':archived="threadWrite.archived"');
    const composers = tags(read("ThreadPanel.vue"), "MessageComposer");
    expect(composers.length).toBeGreaterThan(0);
    for (const composer of composers) {
      expect(composer).toContain(':disabled="!!noVoice"');
      expect(composer).toContain(':archived="archived"');
    }
  });
});

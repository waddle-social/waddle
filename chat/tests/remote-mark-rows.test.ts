import { afterEach, describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { clearRemoteAuthorViewer, setRemoteAuthorViewer } from "../src/lib/remote-author";
import { displayNameDirectory } from "../src/lib/display-names";
import type { TimelineMessage } from "../src/lib/chat-ui";

function row(overrides: Partial<TimelineMessage>) {
  const message: TimelineMessage = {
    id: "m1",
    author: "rawkode",
    authorJid: "rawkode@rawkode.chat",
    body: "hello",
    createdAt: "2026-09-27T10:00:00Z",
    createdAtSource: "archive",
    isSelf: false,
    ...overrides,
  };
  return renderVueComponent("../src/components/chat/UnreadMessageRow.vue", { message }, import.meta.url);
}

afterEach(() => {
  clearRemoteAuthorViewer();
  displayNameDirectory.clear();
});

describe("author rows carry the remote marker", () => {
  test("a remote author's name is followed by the marker", async () => {
    setRemoteAuthorViewer("alice@waddle.example");
    displayNameDirectory.record("rawkode@rawkode.chat", "David Flanagan");
    const html = await row({});
    expect(html).toContain("David Flanagan");
    expect(html.indexOf("David Flanagan")).toBeLessThan(html.indexOf("data-remote-mark"));
    expect(html).toContain("Home server: rawkode.chat");
  });

  test("local authors and room occupants without a real JID get no marker", async () => {
    setRemoteAuthorViewer("alice@waddle.example");
    expect(await row({ author: "bob", authorJid: "bob@waddle.example" })).not.toContain("data-remote-mark");
    expect(
      await row({ author: "nick", authorJid: "lobby@muc.rawkode.chat/nick", authorOccupantJid: "lobby@muc.rawkode.chat/nick" }),
    ).not.toContain("data-remote-mark");
  });
});

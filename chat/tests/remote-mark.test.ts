import { afterEach, describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { clearRemoteAuthorViewer, setRemoteAuthorViewer } from "../src/lib/remote-author";

const render = (jid: string | null) =>
  renderVueComponent("../src/components/ui/RemoteMark.vue", { jid }, import.meta.url);

afterEach(() => clearRemoteAuthorViewer());

describe("RemoteMark", () => {
  test("a remote person gets a focusable button named Remote user with the JID and home server on hover", async () => {
    setRemoteAuthorViewer("alice@waddle.example", (jid) => jid === "lobby@muc.rawkode.chat");
    const html = await render("rawkode@rawkode.chat");
    expect(html).toContain("<button");
    expect(html).toContain('aria-label="Remote user"');
    expect(html).toContain('title="rawkode@rawkode.chat · Home server: rawkode.chat"');
    expect(html).toContain("data-remote-mark");
  });

  test("renders nothing for local people, rooms, unknown JIDs", async () => {
    setRemoteAuthorViewer("alice@waddle.example", (jid) => jid === "lobby@muc.rawkode.chat");
    for (const jid of ["bob@waddle.example", "lobby@muc.rawkode.chat", "lobby@muc.rawkode.chat/nick", "", null]) {
      const html = await render(jid);
      expect(html).not.toContain("data-remote-mark");
      expect(html).not.toContain("Remote user");
    }
  });
});

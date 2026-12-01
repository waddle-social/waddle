import { afterEach, describe, expect, test } from "bun:test";
import {
  clearRemoteAuthorViewer,
  isRemoteJid,
  remoteAuthorInfo,
  REMOTE_USER_LABEL,
  setRemoteAuthorViewer,
} from "../src/lib/remote-author";

afterEach(() => clearRemoteAuthorViewer());

describe("remote author detection", () => {
  test("a person on another domain is remote and discloses JID and home server", () => {
    setRemoteAuthorViewer("alice@waddle.example/web");
    expect(isRemoteJid("rawkode@rawkode.chat")).toBe(true);
    expect(remoteAuthorInfo("rawkode@rawkode.chat/phone")).toEqual({
      bareJid: "rawkode@rawkode.chat",
      homeServer: "rawkode.chat",
      label: REMOTE_USER_LABEL,
      summary: "rawkode@rawkode.chat · Home server: rawkode.chat",
    });
    expect(REMOTE_USER_LABEL).toBe("Remote user");
  });

  test("local people are never remote, whatever the case or a trailing dot", () => {
    setRemoteAuthorViewer("alice@Waddle.Example");
    expect(isRemoteJid("bob@waddle.example")).toBe(false);
    expect(isRemoteJid("Bob@WADDLE.example./laptop")).toBe(false);
  });

  test("no marker without a real JID, for rooms, services, or an unbound viewer", () => {
    expect(isRemoteJid("rawkode@rawkode.chat")).toBe(false);
    setRemoteAuthorViewer("alice@waddle.example", (jid) => jid === "lobby@muc.rawkode.chat");
    expect(isRemoteJid(null)).toBe(false);
    expect(isRemoteJid("")).toBe(false);
    expect(isRemoteJid("rawkode")).toBe(false);
    expect(isRemoteJid("rawkode.chat")).toBe(false);
    expect(isRemoteJid("@rawkode.chat")).toBe(false);
    expect(isRemoteJid("lobby@muc.rawkode.chat")).toBe(false);
    expect(isRemoteJid("lobby@muc.rawkode.chat/nick")).toBe(false);
    expect(isRemoteJid("rawkode@rawkode.chat")).toBe(true);
  });
});

import { describe, expect, test } from "bun:test";

import { type Feed, type FeedItem, parseSignedBuild, promote, publishUnstable, renderAppcast } from "./update-feed";

const item = (build: number, version = "0.2.0"): FeedItem => ({
  build,
  version,
  url: `https://example.test/${build}/waddle-macos.dmg`,
  length: 52_000_000,
  edSignature: `sig-${build}`,
  minimumSystemVersion: "14.0",
  publishedAt: "2026-12-02T12:00:00Z",
  notes: `notes for ${build}`,
});

const empty: Feed = { release: null, unstable: null };

describe("publishUnstable", () => {
  test("the newest build replaces the unstable item and leaves the release alone", () => {
    const feed = publishUnstable({ release: item(100, "0.1.0"), unstable: item(150) }, item(200));
    expect(feed.unstable?.build).toBe(200);
    expect(feed.release?.build).toBe(100);
  });

  test("an older build finishing late does not move the channel back", () => {
    const feed = publishUnstable({ release: null, unstable: item(200) }, item(150));
    expect(feed.unstable?.build).toBe(200);
  });
});

describe("promote", () => {
  test("a build becomes the release", () => {
    expect(promote(empty, item(200)).release?.build).toBe(200);
  });

  test("a marketing version is released once", () => {
    expect(() => promote({ release: item(100), unstable: null }, item(200))).toThrow(/0\.2\.0 is already the release/);
  });

  test("promoting the release again changes nothing", () => {
    const feed: Feed = { release: item(200), unstable: null };
    expect(promote(feed, { ...item(200), notes: "second run" })).toBe(feed);
  });

  test("a release is never older than the one before it", () => {
    expect(() => promote({ release: item(200, "0.2.0"), unstable: null }, item(100, "0.3.0"))).toThrow(/not newer/);
  });
});

describe("parseSignedBuild", () => {
  const signed = { build: 200, version: "0.2.0", length: 5, edSignature: "sig", minimumSystemVersion: "14.0" };

  test("a complete build is accepted", () => {
    expect(parseSignedBuild(JSON.stringify(signed))).toEqual(signed);
  });

  test("a refusal names the fields and repeats none of their values", () => {
    const broken = JSON.stringify({ ...signed, length: 0, edSignature: 7 });
    expect(() => parseSignedBuild(broken)).toThrow("the signed build is incomplete: length, edSignature");
  });

  test.each([{ edSignature: "" }, { length: 0 }, { build: "200" }, { version: undefined }, { minimumSystemVersion: "" }])(
    "a build with %j is refused",
    (broken) => {
      expect(() => parseSignedBuild(JSON.stringify({ ...signed, ...broken }))).toThrow(/incomplete/);
    },
  );
});

describe("renderAppcast", () => {
  test("the release is on the default channel and main's build on unstable", () => {
    const xml = renderAppcast({ release: item(100, "0.1.0"), unstable: item(200) });
    const [release, unstable] = xml.split("<item>").slice(1);
    expect(release).toContain("<sparkle:version>100</sparkle:version>");
    expect(release).toContain("<sparkle:shortVersionString>0.1.0</sparkle:shortVersionString>");
    expect(release).not.toContain("<sparkle:channel>");
    expect(release).toContain('sparkle:edSignature="sig-100"');
    expect(release).toContain('length="52000000"');
    expect(release).toContain("<pubDate>Wed, 02 Dec 2026 12:00:00 GMT</pubDate>");
    expect(unstable).toContain("<sparkle:version>200</sparkle:version>");
    expect(unstable).toContain("<sparkle:channel>unstable</sparkle:channel>");
  });

  test("a promoted build is not listed a second time as unstable", () => {
    const xml = renderAppcast({ release: item(200), unstable: item(200) });
    expect(xml.split("<item>").length - 1).toBe(1);
    expect(xml).not.toContain("<sparkle:channel>");
  });

  test("notes are text, never markup", () => {
    const xml = renderAppcast({ release: { ...item(100), notes: "Faster <b>scroll</b> & search\nFixes ]]> too" }, unstable: null });
    expect(xml).toContain("Faster &lt;b&gt;scroll&lt;/b&gt; &amp; search<br>Fixes ]]&gt; too");
  });

  test("an empty feed is still a feed", () => {
    expect(renderAppcast(empty)).toContain("<channel>");
  });
});

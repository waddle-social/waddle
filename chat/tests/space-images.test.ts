import { describe, expect, test as it } from "bun:test";
import { withFakeDomParser } from "./helpers/disco-xml";
import { isFirstPartyImageUrl, parseSpaceImages, spaceImagesDomain, SPACE_AVATAR_ITEM, SPACE_BANNER_ITEM } from "@/lib/xmpp/space-images";

function items(xml: string): Element {
  const doc = new DOMParser().parseFromString(
    `<iq xmlns="jabber:client"><pubsub xmlns="http://jabber.org/protocol/pubsub"><items node="space">${xml}</items></pubsub></iq>`,
    "text/xml",
  );
  return doc.getElementsByTagNameNS("http://jabber.org/protocol/pubsub", "items")[0]!;
}

function imageItem(id: string, url: string, type = "image/png"): string {
  return `<item id="${id}"><metadata xmlns="urn:xmpp:avatar:metadata"><info bytes="10" id="abc" type="${type}" url="${url}"/></metadata></item>`;
}

describe("space images", () => {
  it("reads the avatar and banner on the home domain", () => withFakeDomParser(async () => {
    const images = parseSpaceImages(
      items(imageItem(SPACE_AVATAR_ITEM, "https://upload.example.org/a.png") + imageItem(SPACE_BANNER_ITEM, "https://example.org/b.png")),
      "example.org",
    );
    expect(images).toEqual({ avatarUrl: "https://upload.example.org/a.png", bannerUrl: "https://example.org/b.png" });
  }));

  it("ignores URLs on other hosts, insecure URLs and non-image types", () => withFakeDomParser(async () => {
    const images = parseSpaceImages(
      items(
        imageItem(SPACE_AVATAR_ITEM, "https://elsewhere.test/a.png") +
          imageItem(SPACE_BANNER_ITEM, "http://example.org/b.png") +
          imageItem("urn:other", "https://example.org/c.png"),
      ),
      "example.org",
    );
    expect(images).toEqual({});
    expect(parseSpaceImages(items(imageItem(SPACE_AVATAR_ITEM, "https://example.org/a", "text/html")), "example.org")).toEqual({});
  }));

  it("matches the home domain on a label boundary", () => {
    expect(isFirstPartyImageUrl("https://notexample.org/a.png", "example.org")).toBe(false);
    expect(isFirstPartyImageUrl("https://example.org.evil.test/a.png", "example.org")).toBe(false);
    expect(isFirstPartyImageUrl("https://EXAMPLE.org./a.png", "example.org")).toBe(true);
    expect(isFirstPartyImageUrl("not a url", "example.org")).toBe(false);
  });
});

describe("spaceImagesDomain", () => {
  it("is the server behind a Spaces service", () => {
    expect(spaceImagesDomain("spaces.Example.org")).toBe("example.org");
    expect(spaceImagesDomain("example.org")).toBe("example.org");
    expect(spaceImagesDomain("spaces.example.org/res")).toBe("example.org");
  });
});

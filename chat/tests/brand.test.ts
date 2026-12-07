import { afterEach, describe, expect, test } from "bun:test";
import { setAssetBase } from "../src/lib/asset-url";
import {
  brandDocumentTitle,
  brandFaviconUrl,
  brandLogoUrl,
  brandName,
  isHomeserverLocked,
  setBrand,
  setHomeserverLocked,
} from "../src/lib/brand";

describe("brand", () => {
  afterEach(() => {
    setBrand(undefined);
    setHomeserverLocked(false);
    setAssetBase("/");
  });

  test("defaults to Waddle with the packaged logo and favicon", () => {
    expect(brandName()).toBe("Waddle");
    expect(brandDocumentTitle()).toBe("Waddle");
    expect(brandDocumentTitle("* ")).toBe("* Waddle");
    expect(brandLogoUrl()).toBe("/waddle-logo.svg");
    expect(brandFaviconUrl()).toBe("/favicon-32x32.png");
  });

  test("a host brand replaces the name, title template, logo and favicon", () => {
    setBrand({ name: "Rawkode Chat", documentTitle: "{name} · Community", logo: "/rawkode.svg", favicon: "/r.png" });
    expect(brandName()).toBe("Rawkode Chat");
    expect(brandDocumentTitle("* ")).toBe("* Rawkode Chat · Community");
    expect(brandLogoUrl()).toBe("/rawkode.svg");
    expect(brandFaviconUrl()).toBe("/r.png");
  });

  test("packaged logo follows the asset base", () => {
    setAssetBase("/_waddle/");
    setBrand({ name: "Acme" });
    expect(brandLogoUrl()).toBe("/_waddle/waddle-logo.svg");
  });

  test("the homeserver lock is off unless a host sets it", () => {
    expect(isHomeserverLocked()).toBe(false);
    setHomeserverLocked(true);
    expect(isHomeserverLocked()).toBe(true);
  });
});

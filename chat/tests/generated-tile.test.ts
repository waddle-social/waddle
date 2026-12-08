import { describe, expect, test } from "bun:test";
import { generatedTile } from "../src/lib/generated-tile";

describe("generatedTile", () => {
  test("uses the first letter, uppercased, and ignores surrounding space", () => {
    expect(generatedTile("  studio").initial).toBe("S");
    expect(generatedTile("éclair").initial).toBe("É");
  });

  test("keeps the same tint for the same name in any case", () => {
    expect(generatedTile("Studio").tint).toBe(generatedTile("studio").tint);
    expect(generatedTile("Studio").tint).toBe(generatedTile(" STUDIO ").tint);
  });

  test("spreads different names over the tints", () => {
    const tints = new Set(["Studio", "Planning", "Ops", "General", "Rawkode", "Waddle", "Lounge"].map((name) => generatedTile(name).tint));
    expect(tints.size).toBeGreaterThan(1);
  });

  test("answers a placeholder for an empty name", () => {
    expect(generatedTile("   ").initial).toBe("?");
  });
});

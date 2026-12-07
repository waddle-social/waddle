import { describe, expect, test } from "bun:test";
import { rejectionDetail } from "../src/lib/xmpp/client-connection";

describe("rejectionDetail", () => {
  test("prefers the server's text", () => {
    expect(rejectionDetail({ error_type: "auth", condition: "forbidden", text: " Not allowed " })).toBe("Not allowed");
  });
  test("falls back to the condition", () => {
    expect(rejectionDetail({ error_type: "auth", condition: "forbidden" })).toBe("forbidden");
    expect(rejectionDetail({ error_type: "cancel", condition: "item-not-found", text: "" })).toBe("item not found");
  });
  test("is undefined without an error", () => {
    expect(rejectionDetail(undefined)).toBeUndefined();
  });
});

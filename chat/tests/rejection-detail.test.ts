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
  test("says an archived room's refusal in the app's own words", () => {
    const detail = rejectionDetail({
      error_type: "cancel",
      condition: "not-allowed",
      text: "This room is archived and closed to new activity.",
      application_condition: { namespace: "urn:waddle:meeting:0", name: "archived" },
    });
    expect(detail).toBe("This room is archived. You can read it, but nothing new can be added.");
  });
  test("is undefined without an error", () => {
    expect(rejectionDetail(undefined)).toBeUndefined();
  });
});

import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

// The connection banner and the "Update ready" notice are app-wide: the chat
// shell mounts them once, so they also show on pages without a conversation.
describe("connection notice UI", () => {
  test("the conversation surface no longer mounts the connection or update banners", () => {
    const source = readFileSync(new URL("../src/components/chat/ContentArea.vue", import.meta.url), "utf8");
    expect(source).not.toContain("<ConnectionNotice");
    expect(source).not.toContain("Update ready");
    expect(source).not.toContain("recoverSupersededSession");
    // The header keeps its compact connection chip.
    expect(source).toContain(':connection-notice="connectionNotice"');
  });

  test("the banner offers its action only when the notice has one", () => {
    const notice = readFileSync(new URL("../src/components/chat/ConnectionNotice.vue", import.meta.url), "utf8");
    expect(notice).toContain('v-if="notice.actionLabel"');
    expect(notice).toContain("$emit('action')");
  });
});

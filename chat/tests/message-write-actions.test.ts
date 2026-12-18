import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { messageWriteActions } from "../src/components/chat/message-write-actions";
import { renderVueComponent } from "./helpers/render-vue-sfc";

const source = (path: string) => readFileSync(new URL(`../src/components/${path}`, import.meta.url), "utf8");

describe("messageWriteActions", () => {
  const open = { isSelf: false, canModerate: false, canPin: false, readOnly: false };

  test("someone else's message can be reacted to, and no more without a permission", () => {
    expect(messageWriteActions(open)).toEqual({ canReact: true, canEdit: false, canPin: false, canDelete: false });
  });

  test("your own message can be edited and deleted; a moderator deletes, a pinner pins", () => {
    expect(messageWriteActions({ ...open, isSelf: true })).toMatchObject({ canEdit: true, canDelete: true });
    expect(messageWriteActions({ ...open, canModerate: true })).toMatchObject({ canEdit: false, canDelete: true });
    expect(messageWriteActions({ ...open, canPin: true }).canPin).toBe(true);
  });

  test("an archived room's messages offer no change, whoever asks", () => {
    expect(messageWriteActions({ isSelf: true, canModerate: true, canPin: true, readOnly: true }))
      .toEqual({ canReact: false, canEdit: false, canPin: false, canDelete: false });
  });
});

describe("a message's actions in an archived room", () => {
  const closed = { canReply: false, threadReplyCount: 0, canPin: false, isPinned: false, canEdit: false, canReact: false, hideThreadAction: true, canDelete: false };
  const all = { canReply: true, threadReplyCount: 0, canPin: true, isPinned: false, canEdit: true, canReact: true, hideThreadAction: false, canDelete: true };
  const toolbar = (props: Record<string, unknown>) => renderVueComponent(
    "../src/components/chat/MessageHoverToolbar.vue",
    { pickerOpen: false, visibilityClass: "", reactionModeSelected: false, ...props },
    import.meta.url,
  );

  test("the toolbar offers no reaction and no edit", async () => {
    const html = await toolbar(closed);
    expect(html).not.toContain("React with");
    expect(html).not.toContain('aria-label="Add reaction"');
    expect(html).not.toContain('aria-label="Edit"');
    expect(html).not.toContain('aria-label="Reply"');
  });

  test("the toolbar of a room that takes changes offers them", async () => {
    const html = await toolbar(all);
    expect(html).toContain("React with");
    expect(html).toContain('aria-label="Add reaction"');
    expect(html).toContain('aria-label="Edit"');
  });

  test("the action sheet offers reactions and Edit only where the toolbar does", () => {
    const sheet = source("chat/MessageActionSheet.vue");
    expect(sheet).toContain('<div v-if="canReact" :class="c.reactions">');
    expect(sheet).toMatch(/v-if="canEdit"[\s\S]{0,120}emit\('edit'\)/);
    expect(sheet).not.toContain('v-if="isSelf"');
  });

  test("the message card gives both what the room allows, and sends no reaction it does not offer", () => {
    const card = source("chat/MessageCard.vue");
    expect(card).toContain("readOnly: !!props.readOnly,");
    expect(card).toContain("if (!writeActions.value.canReact) return;");
    for (const child of ["<MessageHoverToolbar", "<MessageActionSheet"]) {
      const wiring = card.slice(card.indexOf(child), card.indexOf("/>", card.indexOf(child)));
      expect(wiring).toContain(':can-pin="writeActions.canPin"');
      expect(wiring).toContain(':can-edit="writeActions.canEdit"');
      expect(wiring).toContain(':can-react="writeActions.canReact"');
      expect(wiring).toContain(':can-delete="canDelete"');
    }
    expect(card).toContain(':can-add="!isUnsent && writeActions.canReact"');
    expect(card).toContain("const canDelete = computed(() => writeActions.value.canDelete);");
    // ArrowUp in an empty composer opens no edit form either.
    expect(card).toContain("if (request && writeActions.value.canEdit) startEdit();");
  });

  test("the timeline and the thread panel tell their messages that the room is archived", () => {
    expect(source("chat/ContentArea.vue")).toContain(':read-only="roomArchived"');
    expect(source("chat/ThreadPanel.vue").match(/:read-only="archived"/g)?.length).toBe(2);
  });

  test("nobody pins in an archived room: not from a message, not from the pinned panel", () => {
    expect(source("chat/ContentArea.vue")).toMatch(/const currentUserCanPin = computed\(\(\) => \{\n[^\n]*\n  if \(roomArchived\.value\) return false;/);
    expect(source("chat/ChatReadyShell.vue")).toMatch(/const activeCanPin = computed\(\(\) => \{\n[^\n]*\n  if \(threadWrite\.value\.archived\) return false;/);
  });

  test("a file dropped on a room that takes no messages is not attached", () => {
    expect(source("chat/ContentArea.vue")).toMatch(/function onDrop\(e: DragEvent\) \{[\s\S]{0,160}if \(roomClosedToUser\.value\) return;\n  const files = extractDroppedFiles\(e\);/);
  });

  test("the calendar offers Join for a room the user is in, unless it is archived", () => {
    const shell = source("chat/ChatReadyShell.vue");
    expect(shell).toContain(':can-join-room="canJoinMeetingRoom"');
    expect(shell).toContain("return isRoomInMyList(roomJid) && !isRoomArchived(roomJid);");
  });
});

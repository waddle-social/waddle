// Conversation UX: drafts kept per conversation, the "N new" pill, and the
// rows and labels a reader sees for unsent, grouped and empty states.
import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import { effectScope, nextTick, ref } from "vue";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { readFileSync } from "node:fs";
import {
  clearComposerDrafts,
  composerDraftScope,
  discardComposerDraft,
  settleDetachedSend,
  stashComposerDraft,
  takeComposerDraft,
} from "../src/components/chat/composer-drafts";
import { getComposerEscapeAction } from "../src/lib/reply-ux";
import { claimEscape, declineEscape, isEscapeUsed } from "../src/lib/escape-key";
import type { PendingAttachment } from "../src/components/chat/composer-attachments";
import { useJumpToLiveEdge } from "../src/ui/use-jump-to-live-edge";
import type { TimelineMessage } from "../src/lib/chat-ui";

function attachment(id: string): PendingAttachment {
  return { id, file: new Blob(["x"]), previewUrl: `blob:${id}`, name: `${id}.png`, mediaType: "image/png", size: 1, previewKind: "image" };
}

const doc = (text: string) => ({ type: "doc", content: [{ type: "paragraph", content: [{ type: "text", text }] }] });

describe("composer drafts", () => {
  const revoked: string[] = [];
  const realRevoke = URL.revokeObjectURL;
  beforeEach(() => {
    revoked.length = 0;
    URL.revokeObjectURL = (url: string) => void revoked.push(url);
  });
  afterEach(() => {
    URL.revokeObjectURL = realRevoke;
  });

  test("each conversation gets its own draft back, once", () => {
    stashComposerDraft("room-a", { doc: doc("for a"), attachments: [attachment("a1")] });
    stashComposerDraft("room-b", { doc: doc("for b"), attachments: [] });

    expect(takeComposerDraft("room-b")).toEqual({ doc: doc("for b"), attachments: [] });
    const a = takeComposerDraft("room-a");
    expect(a?.doc).toEqual(doc("for a"));
    expect(a?.attachments.map((entry) => entry.id)).toEqual(["a1"]);
    // Handed over: the composer owns the attachments now, nothing is revoked.
    expect(takeComposerDraft("room-a")).toBeNull();
    expect(revoked).toEqual([]);
  });

  test("an empty composer keeps no draft", () => {
    stashComposerDraft("room-a", { doc: null, attachments: [] });
    expect(takeComposerDraft("room-a")).toBeNull();
  });

  test("a discarded or replaced draft releases its preview URLs", () => {
    stashComposerDraft("room-a", { doc: null, attachments: [attachment("a1"), attachment("a2")] });
    // Re-stashing with a1 still attached keeps a1 and releases a2.
    stashComposerDraft("room-a", { doc: null, attachments: [attachment("a1")] });
    expect(revoked).toEqual(["blob:a2"]);
    discardComposerDraft("room-a");
    expect(revoked).toEqual(["blob:a2", "blob:a1"]);
    expect(takeComposerDraft("room-a")).toBeNull();
  });
});

describe("composer drafts: accounts and sends in flight", () => {
  const revoked: string[] = [];
  const realRevoke = URL.revokeObjectURL;
  beforeEach(() => {
    revoked.length = 0;
    URL.revokeObjectURL = (url: string) => void revoked.push(url);
  });
  afterEach(() => {
    URL.revokeObjectURL = realRevoke;
  });
  const source = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  const composer = () => source("../src/components/chat/MessageComposer.vue");

  test("two accounts in the same conversation keep separate drafts; sign-out drops one account's", () => {
    const a = composerDraftScope("alice@one.example", "channels::general:");
    const b = composerDraftScope("alice@two.example", "channels::general:");
    expect(a).not.toBe(b);
    stashComposerDraft(a, { doc: doc("from one"), attachments: [attachment("a1")] });
    stashComposerDraft(b, { doc: doc("from two"), attachments: [attachment("b1")] });

    clearComposerDrafts("alice@one.example");
    expect(revoked).toEqual(["blob:a1"]);
    expect(takeComposerDraft(a)).toBeNull();
    expect(takeComposerDraft(b)?.doc).toEqual(doc("from two"));
    // The composer builds its scope from the shell's account key, and sign-out clears it.
    expect(composer()).toContain("composerDraftScope(accountKey(), props.draftScope)");
    expect(source("../src/components/chat/ChatReadyShell.vue")).toContain("provide(composerAccountKey,");
    expect(source("../src/shell/controllers/use-connection-lifecycle.ts")).toContain("clearComposerDrafts(accountKey)");
  });

  test("a send that succeeds after its composer left drops the text kept there", () => {
    stashComposerDraft("room-a", { doc: doc("sent text"), attachments: [] });
    settleDetachedSend({ scope: "room-a", attachments: [attachment("a1")] }, true);
    expect(takeComposerDraft("room-a")).toBeNull();
    expect(revoked).toEqual(["blob:a1"]);
  });

  test("a send that fails after its composer left keeps its text and gets its attachments back", () => {
    stashComposerDraft("room-a", { doc: doc("try again"), attachments: [attachment("later")] });
    settleDetachedSend({ scope: "room-a", attachments: [attachment("a1")] }, false);
    // Nothing is released while it can still be restored.
    expect(revoked).toEqual([]);
    const kept = takeComposerDraft("room-a");
    expect(kept?.doc).toEqual(doc("try again"));
    expect(kept?.attachments.map((entry) => entry.id)).toEqual(["a1", "later"]);

    // Without a scope there is nowhere to keep them.
    settleDetachedSend({ scope: null, attachments: [attachment("a2")] }, false);
    expect(revoked).toEqual(["blob:a2"]);
  });

  test("one send settling leaves another conversation's send in flight", () => {
    const first = { scope: "room-a", attachments: [attachment("a1")] };
    const second = { scope: "room-b", attachments: [attachment("b1")] };
    settleDetachedSend(second, true);
    expect(revoked).toEqual(["blob:b1"]);
    settleDetachedSend(first, false);
    expect(takeComposerDraft("room-a")?.attachments.map((entry) => entry.id)).toEqual(["a1"]);

    // Each send carries its own record; unmounting only marks the composer gone.
    expect(composer()).toContain("(ok) => settleSend(sent, ok)");
    expect(composer()).toContain("if (gone || sent.scope !== appliedScope) settleDetachedSend(sent, ok);");
    expect(composer()).not.toContain("inFlight");
  });

  test("Escape with nothing to cancel is left to the page, which closes the top panel or the search", () => {
    const idle = { showMentions: false, showEmoji: false, showSlash: false, isReplyingTo: false };
    expect(getComposerEscapeAction(idle)).toBe("none");
    expect(getComposerEscapeAction({ ...idle, isReplyingTo: true })).toBe("cancel-reply");
    // "none" returns false to the editor, which declines the key for the page.
    expect(composer()).toMatch(/emit\("cancelReply"\);\s*return true;\s*\}\s*return false;\s*\}/);
    expect(source("../src/components/chat/ChatEditor.vue")).toContain("else if (!props.escapeHandler()) declineEscape(event);");

    // ProseMirror prevents the default of every Escape, so that alone says nothing.
    const event = { defaultPrevented: true, preventDefault() {} } as unknown as Event;
    expect(isEscapeUsed(event)).toBe(true);
    declineEscape(event);
    expect(isEscapeUsed(event)).toBe(false);
    // The first layer that closes claims it: one press, one layer.
    claimEscape(event);
    expect(isEscapeUsed(event)).toBe(true);
    expect(isEscapeUsed({ defaultPrevented: false } as Event)).toBe(false);

    expect(source("../src/shell/controllers/use-chat-keyboard.ts")).toContain("if (isEscapeUsed(event)) return;");
    expect(source("../src/components/chat/ContentArea.vue")).toContain('e.key === "Escape" && showSearch.value && !isEscapeUsed(e)');
  });
});

describe("jump to latest: new message count", () => {
  function harness() {
    const el = { scrollTop: 0, scrollHeight: 2000, clientHeight: 500 } as HTMLElement;
    const keys = ref(["m1", "m2"]);
    const scope = effectScope();
    const jump = scope.run(() =>
      useJumpToLiveEdge({
        scrollElement: ref(el),
        mode: ref("chat" as const),
        scrollToEdge: mock(() => true),
        rowKeys: () => keys.value,
      }),
    )!;
    return { el, keys, jump, stop: () => scope.stop() };
  }

  test("counts messages that arrive while scrolled away and resets at the live edge", async () => {
    const { el, keys, jump, stop } = harness();
    jump.updateDistance();
    expect(jump.shouldShow.value).toBe(true);
    expect(jump.newCount.value).toBe(0);

    keys.value = [...keys.value, "m3", "m4"];
    await nextTick();
    expect(jump.newCount.value).toBe(2);

    // Older history loading in above is not new.
    keys.value = ["m0", ...keys.value];
    await nextTick();
    expect(jump.newCount.value).toBe(2);

    el.scrollTop = 1500;
    jump.updateDistance();
    expect(jump.shouldShow.value).toBe(false);
    expect(jump.newCount.value).toBe(0);
    stop();
  });

  test("messages that arrive at the live edge are not counted", async () => {
    const { el, keys, jump, stop } = harness();
    el.scrollTop = 1500;
    jump.updateDistance();
    keys.value = [...keys.value, "m3"];
    await nextTick();
    expect(jump.newCount.value).toBe(0);
    stop();
  });

  test("the pill reads N new, else Latest", async () => {
    const path = "../src/components/chat/JumpToLatestButton.vue";
    expect(await renderVueComponent(path, { top: false, newCount: 3 }, import.meta.url)).toContain("3 new");
    const idle = await renderVueComponent(path, { top: false }, import.meta.url);
    expect(idle).toContain("Latest");
    expect(idle).not.toContain("title=");
  });
});

function message(partial: Partial<TimelineMessage> = {}): TimelineMessage {
  return {
    id: "m1",
    author: "alice",
    body: "hello",
    createdAt: "2026-01-01T10:00:00Z",
    isSelf: true,
    replyableId: "sid-1",
    ...partial,
  };
}

function renderCard(msg: TimelineMessage, props: Record<string, unknown> = {}): Promise<string> {
  return renderVueComponent(
    "../src/components/chat/MessageCard.vue",
    { message: msg, hats: [], currentUser: "alice", ...props },
    import.meta.url,
  );
}

describe("message row states", () => {
  test("a failed send says so with Retry and Delete, and offers nothing else", async () => {
    const html = await renderCard(message({ deliveryStatus: "failed", deliveryError: "offline" }));
    expect(html).toContain("data-not-sent");
    expect(html).toMatch(/Not sent(<!--.*?-->)*: offline/);
    expect(html).toContain(">Retry</button>");
    expect(html).toContain(">Delete</button>");
    for (const label of ["Add reaction", "Reply", "Reply in thread", "Edit", "Message actions"]) {
      expect(html).not.toContain(`aria-label="${label}"`);
    }
  });

  test("a failed send with uploaded files offers Delete only", async () => {
    const html = await renderCard(message({
      deliveryStatus: "rejected",
      sharedFiles: [{ url: "https://files.example/a.png", name: "a.png", mediaType: "image/png", size: 1, disposition: "inline" }],
    }));
    expect(html).toContain("data-not-sent");
    expect(html).not.toContain(">Retry</button>");
    expect(html).toContain(">Delete</button>");
  });

  test("a pending send hides the actions until the server has it", async () => {
    const html = await renderCard(message({ deliveryStatus: "sending" }));
    expect(html).not.toContain("data-not-sent");
    expect(html).not.toContain('aria-label="Reply"');
    expect(html).toContain("sending…");
  });

  test("a grouped row still shows (edited) and its delivery state", async () => {
    const edited = await renderCard(message({ isEdited: true }), { grouped: true });
    expect(edited).toContain("data-grouped-status");
    expect(edited).toContain("(edited)");
    const queued = await renderCard(message({ deliveryStatus: "queued" }), { grouped: true });
    expect(queued).toContain("queued");
    const plain = await renderCard(message(), { grouped: true });
    expect(plain).not.toContain("data-grouped-status");
  });

  test("toolbar buttons are named as their tooltips read", async () => {
    const html = await renderCard(message());
    for (const label of ["Add reaction", "Reply", "Reply in thread", "Edit", "More"]) {
      expect(html).toContain(`aria-label="${label}"`);
    }
    expect(html).toMatch(/aria-label="React with [^"]+"/);
    expect(html).not.toContain("Reply to message");
    expect(html).not.toContain("More message actions");
  });

  test("a visitor without voice is not offered Reply or a new thread, but can open one", async () => {
    const quiet = await renderCard(message({ isSelf: false }), { noVoice: true });
    expect(quiet).not.toContain('aria-label="Reply"');
    expect(quiet).not.toContain('aria-label="Reply in thread"');
    const threaded = await renderCard(message({ isSelf: false }), { noVoice: true, threadReplyCount: 2 });
    expect(threaded).toContain('aria-label="Open thread"');
  });

  test("existing reactions end with an add-reaction chip", async () => {
    const html = await renderCard(message({ reactions: { "👍": ["bob"] } }));
    expect(html.match(/aria-label="Add reaction"/g)?.length).toBe(2);
  });
});

describe("empty timeline copy", () => {
  const path = "../src/components/chat/TimelineEmptyState.vue";
  test("a group DM is named as a conversation, not a #room", async () => {
    const html = await renderVueComponent(
      path,
      { variant: "quiet", isForumChannel: false, channelName: "Ana, Bo", isGroupDm: true },
      import.meta.url,
    );
    expect(html).toContain("This is the start of Ana, Bo");
    expect(html).not.toContain("#Ana");
  });

  test("a room keeps its # name", async () => {
    const html = await renderVueComponent(
      path,
      { variant: "quiet", isForumChannel: false, channelName: "general" },
      import.meta.url,
    );
    expect(html).toContain("quiet in #general");
  });
});

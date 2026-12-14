import { describe, expect, test, mock } from "bun:test";
import { effectScope, nextTick, watch } from "vue";
import { useComposerAutocomplete } from "../src/components/chat/composables/use-composer-autocomplete";
import { tiptapToRichMessage, renderRichMessageHtml } from "../src/lib/rich-message";
import { createChatEditorExtensions } from "../src/lib/editor/chat-editor-extensions";
import { getSchema, type JSONContent } from "@tiptap/core";
import type { MentionCandidate } from "../src/lib/mentions";
import { displayNameDirectory } from "../src/lib/display-names";
import type { DiscoveredExtensionCommand } from "../src/lib/xmpp/extension-commands";
import type { SlashInvocation } from "../src/lib/slash-dispatch";
import type { BuiltinSlashOutcome } from "../src/lib/slash-builtins";
import { slashCandidateName } from "../src/lib/slash-candidates";

interface ChainRecord {
  focused: boolean;
  insertContentAt?: { range: { from: number; to: number }; content: string | JSONContent[] };
  setTextSelection?: { from: number; to: number };
  insertContent?: string;
}

/**
 * Minimal ProseMirror/TipTap stand-in: a doc made of paragraphs, a
 * collapsed cursor at (paragraph, offset), and a recording command chain.
 */
function makeEditor(paragraphs: string[], cursor: { para: number; offset: number }) {
  let pos = 1;
  for (let i = 0; i < cursor.para; i += 1) pos += (paragraphs[i]?.length ?? 0) + 2;
  pos += cursor.offset;

  const chains: ChainRecord[] = [];
  const doc = {
    firstChild: paragraphs.length > 0
      ? {
          type: { name: "paragraph" },
          textContent: paragraphs[0],
          nodeSize: paragraphs[0].length + 2,
        }
      : null,
    textBetween(from: number, to: number, blockSeparator = "\n") {
      const before = paragraphs.slice(0, cursor.para);
      const current = paragraphs[cursor.para]?.slice(0, cursor.offset) ?? "";
      void from;
      void to;
      return [...before, current].join(blockSeparator);
    },
  };
  const editor = {
    isActive: (_mark: string) => false,
    state: { selection: { empty: true, from: pos }, doc },
    chain() {
      const record: ChainRecord = { focused: false };
      const api = {
        focus() {
          record.focused = true;
          return api;
        },
        insertContentAt(range: { from: number; to: number }, content: string | JSONContent[]) {
          record.insertContentAt = { range, content };
          return api;
        },
        setTextSelection(range: { from: number; to: number }) {
          record.setTextSelection = range;
          return api;
        },
        insertContent(content: string) {
          record.insertContent = content;
          return api;
        },
        run() {
          chains.push(record);
        },
      };
      return api;
    },
  };
  return { editor, chains, pos };
}

function pickedMention(username: string, label = `@${username}`) {
  return [
    { type: "text", text: label, marks: [{ type: "pickedMention", attrs: { jid: `${username}@example.com`, label } }] },
    { type: "text", text: " " },
  ];
}

function candidate(username: string): MentionCandidate {
  return { username, jid: `${username}@example.com`, kind: "member" };
}

function command(overrides: Partial<DiscoveredExtensionCommand> = {}): DiscoveredExtensionCommand {
  return {
    serviceJid: "ext.example.com",
    node: "poll#create",
    name: "Create poll",
    scope: "global",
    composerPrefix: "poll",
    ...overrides,
  };
}

function makeHarness(options: {
  editor?: ReturnType<typeof makeEditor>["editor"] | null;
  mentions?: MentionCandidate[];
  commands?: DiscoveredExtensionCommand[];
  inMuc?: boolean;
  slashSubmitBlocked?: boolean;
  dispatcher?: (invocation: SlashInvocation) => Promise<boolean>;
  runBuiltinSlash?: (outcome: BuiltinSlashOutcome) => void;
  searchMentionDirectory?: (query: string) => void;
} = {}) {
  const scope = effectScope();
  let api: ReturnType<typeof useComposerAutocomplete> | undefined;
  scope.run(() => {
    api = useComposerAutocomplete({
      getTiptapEditor: () => options.editor ?? null,
      mentionCandidates: () => options.mentions ?? [],
      slashCommands: () => options.commands ?? [],
      inMuc: () => options.inMuc ?? true,
      slashSubmitBlocked: () => options.slashSubmitBlocked ?? false,
      dispatchSlashCommand: () => options.dispatcher,
      runBuiltinSlash: options.runBuiltinSlash ?? (() => {}),
      searchMentionDirectory: options.searchMentionDirectory,
    });
  });
  if (!api) throw new Error("composable did not initialize");
  return { api, stop: () => scope.stop() };
}

describe("useComposerAutocomplete mention trigger", () => {
  test("arms on @prefix, filters candidates, and inserts over the trigger range", () => {
    const { editor, chains, pos } = makeEditor(["hey @al"], { para: 0, offset: 7 });
    const { api, stop } = makeHarness({
      editor,
      mentions: [candidate("alice"), candidate("bob")],
    });

    api.checkAutocompleteFromEditor();
    expect(api.showMentions.value).toBe(true);
    expect(api.mentionResults.value.map((c) => c.username)).toEqual(["alice"]);
    expect(api.autocompleteAction.value).toBe("select-mention");

    api.insertMention(api.mentionResults.value[0]);
    expect(chains).toHaveLength(1);
    expect(chains[0].focused).toBe(true);
    expect(chains[0].insertContentAt).toEqual({
      range: { from: pos - 3, to: pos },
      content: pickedMention("alice"),
    });
    expect(api.showMentions.value).toBe(false);
    stop();
  });

  test("a remote pick keeps its account when the display name is no longer available", () => {
    const jid = "alex@other.example";
    const { editor, chains } = makeEditor(["@al"], { para: 0, offset: 3 });
    const { api, stop } = makeHarness({ editor, mentions: [
      { username: jid, jid, kind: "member" },
      candidate("alex"),
    ] });
    displayNameDirectory.record("alex@example.com", "Alex Smith");
    displayNameDirectory.record(jid, "Alex Smith");
    try {
      api.checkAutocompleteFromEditor();
      api.insertMention(api.mentionResults.value[0]);
    } finally {
      displayNameDirectory.clear();
      stop();
    }
    const picked = chains[0]?.insertContentAt?.content;
    if (!Array.isArray(picked)) throw new Error("The picker lost the selected account");
    const content = [{ type: "text", text: "👋 " }, ...picked];
    const doc = { type: "doc", content: [{ type: "paragraph", content }] };
    const schema = getSchema(createChatEditorExtensions({ includePlaceholder: false }));
    const message = tiptapToRichMessage(schema.nodeFromJSON(doc).toJSON());
    expect(message.body).toBe("👋 @Alex Smith ");
    expect(message.references).toEqual([{ type: "mention", uri: "xmpp:alex@other.example", begin: 2, end: 13 }]);
    expect(renderRichMessageHtml(message)).toContain('data-mention-jid="alex@other.example"');
    picked[0]!.text = "@Someone Else";
    expect(tiptapToRichMessage(doc).references).toEqual([]);
  });

  test("does not turn a code sample into a mention", () => {
    const { editor } = makeEditor(["@al"], { para: 0, offset: 3 });
    editor.isActive = (mark) => mark === "code";
    const { api, stop } = makeHarness({ editor, mentions: [candidate("alice")] });
    api.checkAutocompleteFromEditor();
    expect(api.showMentions.value).toBe(false);
    stop();
  });

  test("matches diacritic usernames against their plain-ASCII query", () => {
    const { editor } = makeEditor(["@an"], { para: 0, offset: 3 });
    const { api, stop } = makeHarness({ editor, mentions: [candidate("Ángela")] });
    api.checkAutocompleteFromEditor();
    expect(api.mentionResults.value.map((c) => c.username)).toEqual(["Ángela"]);
    stop();
  });

  test("filters by display name and inserts `@Display Name` with the selected account", () => {
    displayNameDirectory.record("alice@example.com", "Alice Liddell");
    try {
      const { editor, chains, pos } = makeEditor(["hey @lidd"], { para: 0, offset: 9 });
      const { api, stop } = makeHarness({ editor, mentions: [candidate("alice"), candidate("bob")] });
      api.checkAutocompleteFromEditor();
      expect(api.mentionResults.value.map((c) => c.username)).toEqual(["alice"]);
      api.insertMention(api.mentionResults.value[0]);
      expect(chains[0].insertContentAt).toEqual({
        range: { from: pos - 5, to: pos },
        content: pickedMention("alice", "@Alice Liddell"),
      });
      stop();
    } finally {
      displayNameDirectory.clear();
    }
  });

  test("a non-empty selection clears every popover", () => {
    const { editor } = makeEditor(["hey @al"], { para: 0, offset: 7 });
    const { api, stop } = makeHarness({ editor, mentions: [candidate("alice")] });
    api.checkAutocompleteFromEditor();
    expect(api.showMentions.value).toBe(true);

    (editor.state.selection as { empty: boolean }).empty = false;
    api.checkAutocompleteFromEditor();
    expect(api.showMentions.value).toBe(false);
    stop();
  });
});

describe("useComposerAutocomplete directory mentions", () => {
  test("reports the active @query and clears it when the popover closes", async () => {
    const { editor } = makeEditor(["hey @da"], { para: 0, offset: 7 });
    const queries: string[] = [];
    const { api, stop } = makeHarness({ editor, searchMentionDirectory: (query) => queries.push(query) });
    api.checkAutocompleteFromEditor();
    await nextTick();
    api.clearAutocomplete();
    await nextTick();
    expect(queries).toEqual(["da", ""]);
    stop();
  });

  test("lists server-matched directory users after room members and inserts their username", () => {
    const { editor, chains, pos } = makeEditor(["@da"], { para: 0, offset: 3 });
    const directory: MentionCandidate = { username: "dave", jid: "dave@example.com", kind: "directory" };
    const nameMatched: MentionCandidate = { username: "rawkode", jid: "rawkode@example.com", kind: "directory" };
    const { api, stop } = makeHarness({
      editor,
      mentions: [candidate("dana"), candidate("bob"), directory, nameMatched],
    });
    api.checkAutocompleteFromEditor();
    expect(api.mentionResults.value.map((c) => c.username)).toEqual(["dana", "dave", "rawkode"]);

    api.insertMention(api.mentionResults.value[1]);
    expect(chains[0].insertContentAt).toEqual({ range: { from: pos - 3, to: pos }, content: pickedMention("dave") });
    stop();
  });
});

describe("useComposerAutocomplete emoji trigger", () => {
  test("holds Enter during the first lookup and completes only the current shortcode", async () => {
    const short = makeEditor(["ok :s"], { para: 0, offset: 5 });
    const { api: apiShort, stop: stopShort } = makeHarness({ editor: short.editor });
    apiShort.checkAutocompleteFromEditor();
    expect(apiShort.showEmoji.value).toBe(false);
    stopShort();

    const text = ["ok :smile"];
    const long = makeEditor(text, { para: 0, offset: 9 });
    const { api, stop } = makeHarness({ editor: long.editor });
    api.checkAutocompleteFromEditor();
    expect(api.showEmoji.value).toBe(true);
    expect(api.emojiResults.value).toEqual([]);
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(long.chains).toHaveLength(0);

    const unchanged = makeEditor(["ok :pizza"], { para: 0, offset: 9 });
    const waiting = makeHarness({ editor: unchanged.editor });
    waiting.api.checkAutocompleteFromEditor();
    expect(waiting.api.selectAutocompleteResult()).toBe(true);

    text[0] = "ok :pizza";
    api.checkAutocompleteFromEditor();
    await new Promise<void>((resolve) => {
      watch(api.emojiResults, () => resolve(), { once: true });
    });
    expect(unchanged.chains[0]?.insertContentAt?.content).toBe("🍕 ");
    waiting.stop();
    expect(long.chains).toHaveLength(0);
    expect(api.emojiResults.value[0]?.emoji).toBe("🍕");
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(long.chains[0]?.insertContentAt?.content).toBe("🍕 ");
    stop();
  });
});

describe("useComposerAutocomplete slash trigger", () => {
  test("arms on a first-paragraph /prefix and expands a picked candidate", () => {
    const { editor, chains } = makeEditor(["/po"], { para: 0, offset: 3 });
    const { api, stop } = makeHarness({ editor, commands: [command()] });

    api.checkAutocompleteFromEditor();
    expect(api.showSlash.value).toBe(true);
    expect(api.slashPrefix.value).toBe("po");
    expect(api.slashCandidates.value.map(slashCandidateName)).toEqual(["poll"]);
    expect(api.autocompleteAction.value).toBe("select-command");

    api.selectAutocompleteResult();
    expect(chains).toHaveLength(1);
    expect(chains[0].setTextSelection).toEqual({ from: 1, to: 1 + 1 + 2 });
    expect(chains[0].insertContent).toBe("/poll ");
    expect(api.slashPrefix.value).toBe("poll");
    stop();
  });

  test("channel-scoped commands are hidden outside MUCs", () => {
    const { editor } = makeEditor(["/po"], { para: 0, offset: 3 });
    const { api, stop } = makeHarness({
      editor,
      commands: [command({ scope: "channel" })],
      inMuc: false,
    });
    api.checkAutocompleteFromEditor();
    expect(api.slashCandidates.value).toEqual([]);
    expect(api.slashBlocked.value).toBe(true);
    expect(api.autocompleteAction.value).toBe("block-slash");
    // Blocked slash holds the message instead of sending it.
    expect(api.selectAutocompleteResult()).toBe(true);
    stop();
  });

  test("does not arm when the cursor sits in a later paragraph", () => {
    const { editor } = makeEditor(["/poll", "notes"], { para: 1, offset: 5 });
    const { api, stop } = makeHarness({ editor, commands: [command()] });
    api.checkAutocompleteFromEditor();
    expect(api.showSlash.value).toBe(false);
    stop();
  });

  test("Escape dismissal survives re-checks until the /prefix disappears", () => {
    const { editor } = makeEditor(["/poll"], { para: 0, offset: 5 });
    const { api, stop } = makeHarness({ editor, commands: [command()] });
    api.checkAutocompleteFromEditor();
    expect(api.showSlash.value).toBe(true);

    api.dismissSlash();
    api.checkAutocompleteFromEditor();
    expect(api.showSlash.value).toBe(false);
    stop();
  });

  test("submit-slash dispatches the resolved command with its trailing args", async () => {
    const { editor } = makeEditor(["/poll cats or dogs"], { para: 0, offset: 18 });
    const invocations: SlashInvocation[] = [];
    const dispatcher = mock(async (invocation: SlashInvocation) => {
      invocations.push(invocation);
      return true;
    });
    const { api, stop } = makeHarness({ editor, commands: [command()], dispatcher });

    api.checkAutocompleteFromEditor();
    expect(api.autocompleteAction.value).toBe("submit-slash");
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(api.showSlash.value).toBe(false);

    await Promise.resolve();
    expect(dispatcher).toHaveBeenCalledTimes(1);
    expect(invocations[0]?.command.composerPrefix).toBe("poll");
    stop();
  });

  test("a required-but-missing forum title holds slash dispatch", () => {
    const { editor } = makeEditor(["/poll cats"], { para: 0, offset: 10 });
    const dispatcher = mock(async () => true);
    const { api, stop } = makeHarness({
      editor,
      commands: [command()],
      dispatcher,
      slashSubmitBlocked: true,
    });
    api.checkAutocompleteFromEditor();
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(dispatcher).not.toHaveBeenCalled();
    stop();
  });
});

describe("useComposerAutocomplete built-in slash commands", () => {
  function runHarness(text: string, options: Parameters<typeof makeHarness>[0] = {}) {
    const { editor, chains } = makeEditor([text], { para: 0, offset: text.length });
    const outcomes: BuiltinSlashOutcome[] = [];
    const harness = makeHarness({
      editor,
      runBuiltinSlash: (outcome) => outcomes.push(outcome),
      ...options,
    });
    harness.api.checkAutocompleteFromEditor();
    return { ...harness, outcomes, chains };
  }

  test("Enter on `/shrug hi` hands the shrug send rewrite to the composer", () => {
    const dispatcher = mock(async () => true);
    const { api, stop, outcomes } = runHarness("/shrug hi", { dispatcher });
    expect(api.autocompleteAction.value).toBe("submit-slash");
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(outcomes).toEqual([{ kind: "send", rewrite: "shrug" }]);
    expect(api.showSlash.value).toBe(false);
    expect(dispatcher).not.toHaveBeenCalled();
    stop();
  });

  test("`/giphy cats` and its `/gif` alias open the GIF picker with the query", () => {
    for (const text of ["/giphy cats", "/gif cats", "/GIF cats"]) {
      const { api, stop, outcomes } = runHarness(text);
      expect(api.selectAutocompleteResult()).toBe(true);
      expect(outcomes).toEqual([{ kind: "open-gif-picker", query: "cats" }]);
      stop();
    }
  });

  test("presence commands set the manual presence pick", () => {
    const cases: Array<[string, BuiltinSlashOutcome]> = [
      ["/away", { kind: "set-presence", pick: "away" }],
      ["/active", { kind: "set-presence", pick: "available" }],
      ["/dnd", { kind: "set-presence", pick: "dnd" }],
    ];
    for (const [text, expected] of cases) {
      const { api, stop, outcomes } = runHarness(text);
      expect(api.selectAutocompleteResult()).toBe(true);
      expect(outcomes).toEqual([expected]);
      stop();
    }
  });

  test("`/me waves` sends; bare `/me` completes to `/me ` instead of sending", () => {
    const ready = runHarness("/me waves");
    expect(ready.api.selectAutocompleteResult()).toBe(true);
    expect(ready.outcomes).toEqual([{ kind: "send", rewrite: "me" }]);
    ready.stop();

    const bare = runHarness("/me");
    expect(bare.api.slashBlocked.value).toBe(false);
    expect(bare.api.autocompleteAction.value).toBe("select-command");
    expect(bare.api.selectAutocompleteResult()).toBe(true);
    expect(bare.outcomes).toEqual([]);
    expect(bare.chains[0]?.insertContent).toBe("/me ");
    bare.stop();
  });

  test("built-ins are offered outside MUCs and never trip the unknown-command block", () => {
    const { api, stop } = runHarness("/sh", { inMuc: false });
    expect(api.slashCandidates.value.map(slashCandidateName)).toEqual(["shrug"]);
    expect(api.slashBlocked.value).toBe(false);
    stop();
  });

  test("a built-in shadows an extension command with the same name", async () => {
    const dispatcher = mock(async () => true);
    const shadowed = command({ node: "shrug#ext", composerPrefix: "shrug" });
    const { api, stop, outcomes } = runHarness("/shrug hi", { commands: [shadowed], dispatcher });
    expect(api.slashCandidates.value).toEqual([
      { kind: "builtin", command: expect.objectContaining({ name: "shrug" }) },
    ]);
    expect(api.selectAutocompleteResult()).toBe(true);
    await Promise.resolve();
    expect(outcomes).toEqual([{ kind: "send", rewrite: "shrug" }]);
    expect(dispatcher).not.toHaveBeenCalled();
    stop();
  });

  test("unknown commands still block", () => {
    const { api, stop, outcomes } = runHarness("/xyz hi");
    expect(api.slashBlocked.value).toBe(true);
    expect(api.autocompleteAction.value).toBe("block-slash");
    expect(api.selectAutocompleteResult()).toBe(true);
    expect(outcomes).toEqual([]);
    stop();
  });

  test("a missing forum title holds sending built-ins but not local ones", () => {
    const shrug = runHarness("/shrug hi", { slashSubmitBlocked: true });
    expect(shrug.api.selectAutocompleteResult()).toBe(true);
    expect(shrug.outcomes).toEqual([]);
    shrug.stop();

    const giphy = runHarness("/giphy cats", { slashSubmitBlocked: true });
    expect(giphy.api.selectAutocompleteResult()).toBe(true);
    expect(giphy.outcomes).toEqual([{ kind: "open-gif-picker", query: "cats" }]);
    giphy.stop();

    const away = runHarness("/away", { slashSubmitBlocked: true });
    expect(away.api.selectAutocompleteResult()).toBe(true);
    expect(away.outcomes).toEqual([{ kind: "set-presence", pick: "away" }]);
    away.stop();
  });

  test("a bare `/` lists built-ins first, then extension commands", () => {
    const { api, stop } = runHarness("/", { commands: [command()] });
    expect(api.slashCandidates.value.map(slashCandidateName)).toEqual([
      "me", "shrug", "giphy", "away", "active", "dnd", "poll",
    ]);
    stop();
  });

  test("`/ hello` (toolbar-inserted slash) expands a picked built-in over the slash and space", () => {
    const { api, stop, chains } = runHarness("/ hello");
    expect(api.slashPrefix.value).toBe("");
    const shrug = api.slashCandidates.value.find((c) => slashCandidateName(c) === "shrug");
    expect(shrug).toBeDefined();
    api.expandSlashCandidate(shrug!);
    expect(chains[0].setTextSelection).toEqual({ from: 1, to: 3 });
    expect(chains[0].insertContent).toBe("/shrug ");
    expect(api.slashPrefix.value).toBe("shrug");
    stop();
  });
});

describe("useComposerAutocomplete keyboard navigation", () => {
  function keyEvent(key: string): KeyboardEvent {
    return {
      key,
      shiftKey: false,
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      preventDefault() {},
      stopPropagation() {},
    } as unknown as KeyboardEvent;
  }

  test("arrows wrap through the active result list", () => {
    const { editor } = makeEditor(["@"], { para: 0, offset: 1 });
    const { api, stop } = makeHarness({
      editor,
      mentions: [candidate("alice"), candidate("bob")],
    });
    api.checkAutocompleteFromEditor();

    api.onKeydown(keyEvent("ArrowDown"));
    expect(api.selectedIndex.value).toBe(1);
    api.onKeydown(keyEvent("ArrowDown"));
    expect(api.selectedIndex.value).toBe(0);
    api.onKeydown(keyEvent("ArrowUp"));
    expect(api.selectedIndex.value).toBe(1);
    stop();
  });

  test("keys typed outside the editor (e.g. the + menu) are left alone", () => {
    const { editor, chains } = makeEditor(["@"], { para: 0, offset: 1 });
    const editorDom = { contains: (node: unknown) => node === editorDom };
    const menuItem = {};
    (editor as { view?: unknown }).view = { dom: editorDom };
    const { api, stop } = makeHarness({
      editor,
      mentions: [candidate("alice"), candidate("bob")],
    });
    api.checkAutocompleteFromEditor();
    let prevented = false;
    const fromMenu = (key: string) => ({
      ...keyEvent(key),
      target: menuItem,
      preventDefault() {
        prevented = true;
      },
    }) as unknown as KeyboardEvent;

    api.onKeydown(fromMenu("ArrowDown"));
    api.onKeydown(fromMenu("Enter"));
    expect(api.selectedIndex.value).toBe(0);
    expect(chains).toHaveLength(0);
    expect(prevented).toBe(false);

    api.onKeydown({ ...keyEvent("ArrowDown"), target: editorDom } as unknown as KeyboardEvent);
    expect(api.selectedIndex.value).toBe(1);
    stop();
  });

  test("Tab selects the highlighted candidate", () => {
    const { editor, chains } = makeEditor(["@"], { para: 0, offset: 1 });
    const { api, stop } = makeHarness({
      editor,
      mentions: [candidate("alice"), candidate("bob")],
    });
    api.checkAutocompleteFromEditor();
    api.onKeydown(keyEvent("ArrowDown"));
    api.onKeydown(keyEvent("Tab"));
    expect(chains[0]?.insertContentAt?.content).toEqual(pickedMention("bob"));
    stop();
  });
});

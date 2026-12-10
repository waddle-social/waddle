import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import { useSendOrchestration } from "../src/shell/controllers/use-send-orchestration";

async function flushMicrotasks() {
  await Promise.resolve();
  await Promise.resolve();
}

test("an empty conversation cannot send, edit, or load the previous channel", async () => {
  const actions = useSendOrchestration({
    ui: {} as never,
    xmppClient: computed(() => null),
    waddles: {} as never,
    messaging: {} as never,
    dmMessaging: {} as never,
    isActiveDirectDmSurface: () => false,
    activeTarget: computed(() => null),
    activeDmPeer: computed(() => null),
  });

  await actions.sendActiveMessage("must not send");
  await actions.sendThreadMessage("must not send", [], [], undefined, undefined, { threadId: "old-thread" });
  actions.editActiveMessage("old-message", "must not edit");
  actions.retractActiveMessage("old-message");
  actions.reactActiveMessage("old-message", "👍");
  actions.markActiveDisplayed("old-message");
  actions.notifyActiveComposing();
  actions.searchActiveMessages("old-message");
  actions.clearActiveSearch();
  actions.loadOlderActiveMessages();
  actions.loadOlderThreadMessages("old-thread");
  expect(await actions.ensureActiveMessageLoaded("old-message")).toBe(false);
});

describe("send outcomes and GIF picks", () => {
  function roomActions(sendMessage: (...args: unknown[]) => Promise<boolean>, editMessage = async () => true) {
    const messaging = { sendMessage, editMessage };
    return useSendOrchestration({
      ui: { actionError: ref("upload refused") } as never,
      xmppClient: computed(() => null),
      waddles: {} as never,
      messaging: messaging as never,
      dmMessaging: {} as never,
      isActiveDirectDmSurface: () => false,
      activeTarget: computed(() => messaging as never),
      activeDmPeer: computed(() => null),
    });
  }

  test("a GIF is sent with no markup, so no composer draft is cleared", async () => {
    const calls: unknown[][] = [];
    const actions = roomActions(async (...args) => {
      calls.push(args);
      return true;
    });
    actions.sendGif("https://gif.example/a.gif");
    actions.sendGif("https://gif.example/b.gif", { threadId: "thread-1" });
    await flushMicrotasks();
    expect(calls[0]?.slice(0, 2)).toEqual(["https://gif.example/a.gif", undefined]);
    expect(calls[1]?.slice(0, 2)).toEqual(["https://gif.example/b.gif", undefined]);
    expect(calls[1]?.[5]).toEqual({ threadId: "thread-1" });
  });

  test("the composer hears how its send went, with the reason when it failed", async () => {
    const outcomes: unknown[][] = [];
    const done = (...args: unknown[]) => void outcomes.push(args);
    await roomActions(async () => true).sendActiveMessage("hi", [], [], undefined, undefined, undefined, undefined, done);
    await roomActions(async () => false).sendThreadMessage("hi", [], [], undefined, undefined, { threadId: "t" }, undefined, done);
    expect(outcomes).toEqual([[true, undefined], [false, "upload refused"]]);
  });

  test("an edit reports whether it was sent", async () => {
    const outcomes: boolean[] = [];
    roomActions(async () => true, async () => false).editActiveMessage("m1", "new", [], [], undefined, (ok) => outcomes.push(ok));
    await flushMicrotasks();
    expect(outcomes).toEqual([false]);
  });
});

describe("retryActiveLoad", () => {
  test("explicit DM retry recovers a superseded session before reloading", async () => {
    const calls: string[] = [];
    const xmppClient = ref({
      async recoverSupersededSession() {
        calls.push("recover");
      },
    });
    const dmMessaging = {
      async loadMessages(peerJid: string) {
        calls.push(`load:${peerJid}`);
      },
    };

    const { retryActiveLoad } = useSendOrchestration({
      ui: {} as never,
      xmppClient: computed(() => xmppClient.value as never),
      waddles: {} as never,
      messaging: {} as never,
      dmMessaging: dmMessaging as never,
      isActiveDirectDmSurface: () => true,
      activeTarget: computed(() => dmMessaging as never),
      activeDmPeer: computed(() => ({ peerJid: "bob@example.com" })),
    });

    retryActiveLoad();
    await flushMicrotasks();

    expect(calls).toEqual(["recover", "load:bob@example.com"]);
  });

  test("non-DM retry stays inert", async () => {
    let recovered = false;
    let loaded = false;
    const xmppClient = ref({
      async recoverSupersededSession() {
        recovered = true;
      },
    });
    const dmMessaging = {
      async loadMessages() {
        loaded = true;
      },
    };

    const { retryActiveLoad } = useSendOrchestration({
      ui: {} as never,
      xmppClient: computed(() => xmppClient.value as never),
      waddles: {} as never,
      messaging: {} as never,
      dmMessaging: dmMessaging as never,
      isActiveDirectDmSurface: () => false,
      activeTarget: computed(() => dmMessaging as never),
      activeDmPeer: computed(() => ({ peerJid: "bob@example.com" })),
    });

    retryActiveLoad();
    await flushMicrotasks();

    expect(recovered).toBe(false);
    expect(loaded).toBe(false);
  });

  test("revalidates the active DM after recovery before reloading", async () => {
    const calls: string[] = [];
    const activeSurface = ref(true);
    const activePeer = ref<{ peerJid: string } | null>({ peerJid: "alice@example.com" });
    const xmppClient = ref({
      async recoverSupersededSession() {
        calls.push("recover");
        activePeer.value = { peerJid: "bob@example.com" };
      },
    });
    const dmMessaging = {
      async loadMessages(peerJid: string) {
        calls.push(`load:${peerJid}`);
      },
    };

    const { retryActiveLoad } = useSendOrchestration({
      ui: {} as never,
      xmppClient: computed(() => xmppClient.value as never),
      waddles: {} as never,
      messaging: {} as never,
      dmMessaging: dmMessaging as never,
      isActiveDirectDmSurface: () => activeSurface.value,
      activeTarget: computed(() => dmMessaging as never),
      activeDmPeer: computed(() => activePeer.value),
    });

    retryActiveLoad();
    await flushMicrotasks();

    expect(calls).toEqual(["recover"]);
  });
});

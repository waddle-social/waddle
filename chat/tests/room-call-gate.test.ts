import { afterEach, describe, expect, test } from "bun:test";
import { effectScope, nextTick, ref } from "vue";
import { connectionStore } from "../src/lib/connection-store";
import { useMucCallStart, useRoomCallService } from "../src/lib/calls/use-call-start";

async function settle(): Promise<void> {
  for (let i = 0; i < 5; i += 1) {
    await Promise.resolve();
    await nextTick();
  }
}

function withWasmClient(roomCallService: (roomJid: string) => Promise<string | null>): string[] {
  const asked: string[] = [];
  connectionStore.client = {
    xmpp: {
      room_call_service: async (roomJid: string) => {
        asked.push(roomJid);
        return roomCallService(roomJid);
      },
    },
  } as unknown as typeof connectionStore.client;
  return asked;
}

afterEach(() => {
  connectionStore.client = null;
});

describe("room call gate", () => {
  test("offers group calls only in rooms whose own server lists a mixer", async () => {
    withWasmClient(async (roomJid) => (roomJid.endsWith("@muc.waddle.social") ? null : "calls.rawkode.chat"));
    const room = ref("general@muc.rawkode.chat");
    const scope = effectScope();
    const start = scope.run(() => useMucCallStart(() => room.value))!;
    await settle();
    expect(start.canStart.value).toBe(true);

    room.value = "chat@muc.waddle.social";
    await settle();
    expect(start.canStart.value).toBe(false);
    scope.stop();
  });

  test("asks for the room it shows and hides the call UI while unknown", async () => {
    let release: (mixer: string | null) => void = () => {};
    const asked = withWasmClient(() => new Promise((resolve) => { release = resolve; }));
    const scope = effectScope();
    const mixer = scope.run(() => useRoomCallService(() => "chat@muc.waddle.social"))!;
    await settle();
    expect(asked).toEqual(["chat@muc.waddle.social"]);
    expect(mixer.value).toBeNull();
    release("calls.waddle.social");
    await settle();
    expect(mixer.value).toBe("calls.waddle.social");
    scope.stop();
  });

  test("no client means no call service", async () => {
    connectionStore.client = null;
    const scope = effectScope();
    const mixer = scope.run(() => useRoomCallService(() => "general@muc.rawkode.chat"))!;
    await settle();
    expect(mixer.value).toBeNull();
    scope.stop();
  });
});

import { afterEach, describe, expect, test } from "bun:test";
import { RoomEvent, type Room, type RoomOptions } from "livekit-client";
import { CallEngine, type CallEngineEvents } from "../src/lib/calls/engine";
import { useCallEngine } from "../src/lib/calls/use-call-engine";
import { videoCodecSupport } from "../src/lib/calls/video-codec/support";
import { liveKitGrantIsViewer } from "../src/lib/calls/dm-call-activity";
import {
  $callLocalViewer,
  $callViewerKeys,
  forgetCallViewer,
  isViewerPermission,
  resetCallViewers,
  setCallViewer,
} from "../src/lib/calls/call-viewer";
import {
  $callCamEnabled,
  $callMicEnabled,
  $callScreenShareEnabled,
  resetCallControls,
  toggleCam,
  toggleMic,
  toggleScreenShare,
} from "../src/lib/calls/call-controls";
import { $callMediaIssues, recordMediaIssue } from "../src/lib/calls/call-media-issues";
import { buildCallRoster } from "../src/lib/calls/call-roster";
import type { LiveKitJoin } from "../src/lib/calls/types";
import { renderVueComponent } from "./helpers/render-vue-sfc";

const LOCAL = "alice@waddle.test/desktop";
const BOB = "bob@waddle.test/phone";

function base64url(value: object): string {
  return btoa(JSON.stringify(value)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function token(grant: Record<string, unknown>): string {
  const video = { roomJoin: true, room: "room@muc.waddle.test", ...grant };
  return `${base64url({ alg: "HS256", typ: "JWT" })}.${base64url({ video })}.sig`;
}

function join(grant: Record<string, unknown>): LiveKitJoin {
  return {
    url: "wss://livekit.waddle.test",
    room: "room@muc.waddle.test",
    identity: LOCAL,
    token: token(grant),
  };
}

type Permissions = { canPublish: boolean; canSubscribe: boolean };

type StubRoomOptions = {
  permissions?: Permissions;
  remotes?: Array<{ identity: string; permissions?: Permissions }>;
  /** Replaces `room.connect`; receives the room so it can fire SDK events mid-join. */
  connect?: (room: StubRoom) => Promise<void>;
};

type StubRoom = ReturnType<typeof stubRoom>;

function stubRoom(opts: StubRoomOptions = {}) {
  const handlers = new Map<RoomEvent, (...args: never[]) => void>();
  const capture: string[] = [];
  const unpublished: string[] = [];
  const localParticipant = {
    identity: LOCAL,
    isLocal: true,
    permissions: opts.permissions as Permissions | undefined,
    trackPublications: new Map<string, { track: { sid: string } }>(),
    async setMicrophoneEnabled(enabled: boolean) {
      capture.push(`mic:${enabled}`);
    },
    async setCameraEnabled(enabled: boolean) {
      capture.push(`cam:${enabled}`);
    },
    async setScreenShareEnabled(enabled: boolean) {
      capture.push(`screen:${enabled}`);
    },
    async unpublishTrack(track: { sid: string }) {
      unpublished.push(track.sid);
    },
    getTrackPublication() {
      return undefined;
    },
  };
  const room = {
    handlers,
    capture,
    unpublished,
    localParticipant,
    remoteParticipants: new Map(
      (opts.remotes ?? []).map((remote) => [remote.identity, { ...remote, isLocal: false }]),
    ),
    on(event: RoomEvent, handler: (...args: never[]) => void) {
      handlers.set(event, handler);
      return room;
    },
    off(event: RoomEvent, handler: unknown) {
      if (handlers.get(event) === handler) handlers.delete(event);
      return room;
    },
    removeAllListeners() {},
    async connect() {
      await opts.connect?.(room);
    },
    async disconnect() {},
    fire(event: RoomEvent, ...args: unknown[]) {
      (handlers.get(event) as ((...a: unknown[]) => void) | undefined)?.(...args);
    },
  };
  return room;
}

type ViewerEvent = Parameters<CallEngineEvents["participantViewerChanged"]>[0];

function engineWith(...rooms: StubRoom[]) {
  const queue = [...rooms];
  const engine = new CallEngine({
    makeRoom: (_options: RoomOptions) => {
      const next = queue.shift();
      if (!next) throw new Error("no stub room left");
      return next as unknown as Room;
    },
    videoCodecSupport: videoCodecSupport({ encode: ["video/vp8"], decode: ["video/vp8"] }),
  });
  const viewerEvents: ViewerEvent[] = [];
  const deviceErrors: unknown[] = [];
  engine.on("participantViewerChanged", (event) => viewerEvents.push(event));
  engine.on("mediaDevicesError", (event) => deviceErrors.push(event));
  // What the engine last said about this device; false until it says anything.
  const localViewer = () => viewerEvents.filter((event) => event.isLocal).at(-1)?.viewer ?? false;
  return { engine, viewerEvents, deviceErrors, localViewer };
}

const VIEWER: Permissions = { canPublish: false, canSubscribe: true };
const PUBLISHER: Permissions = { canPublish: true, canSubscribe: true };

/** A promise the test settles by hand, to hold `room.connect` open. */
function deferred() {
  let resolve!: () => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

afterEach(() => {
  resetCallViewers();
  // Back to the stores' initial values so later suites start clean.
  resetCallControls(true, true);
});

describe("viewer permission mapping", () => {
  test("a viewer may subscribe but not publish, as on Apple and Android", () => {
    expect(isViewerPermission({ canPublish: false, canSubscribe: true })).toBe(true);
    expect(isViewerPermission({ canPublish: true, canSubscribe: true })).toBe(false);
    expect(isViewerPermission({ canPublish: false, canSubscribe: false })).toBe(false);
    expect(isViewerPermission(undefined)).toBe(false);
  });

  test("only an explicit receive-only grant seeds the viewer state", () => {
    expect(liveKitGrantIsViewer(token({ canPublish: false, canSubscribe: true }))).toBe(true);
    expect(liveKitGrantIsViewer(token({ canPublish: true, canSubscribe: true }))).toBe(false);
    expect(liveKitGrantIsViewer(token({}))).toBe(false);
    expect(liveKitGrantIsViewer(token({ canPublish: false }))).toBe(false);
    expect(liveKitGrantIsViewer("not-a-token")).toBe(false);
  });
});

describe("call viewer store", () => {
  test("tracks local and remote viewers and forgets those who leave", () => {
    setCallViewer({ identity: LOCAL, isLocal: true, viewer: true });
    setCallViewer({ identity: "Bob@Waddle.test/phone", isLocal: false, viewer: true });
    expect($callLocalViewer.get()).toBe(true);
    expect([...$callViewerKeys.get()].sort()).toEqual([LOCAL, BOB]);

    setCallViewer({ identity: LOCAL, isLocal: true, viewer: false });
    expect($callLocalViewer.get()).toBe(false);
    expect([...$callViewerKeys.get()]).toEqual([BOB]);

    forgetCallViewer("Bob@Waddle.test/phone");
    expect($callViewerKeys.get().size).toBe(0);
  });

  test("reset clears every viewer", () => {
    setCallViewer({ identity: LOCAL, isLocal: true, viewer: true });
    setCallViewer({ identity: BOB, isLocal: false, viewer: true });
    resetCallViewers();
    expect($callLocalViewer.get()).toBe(false);
    expect($callViewerKeys.get().size).toBe(0);
  });
});

describe("call engine — viewer", () => {
  test("a receive-only grant skips capture and reports no device error", async () => {
    const room = stubRoom({ permissions: { canPublish: false, canSubscribe: true } });
    const { engine, viewerEvents, deviceErrors, localViewer } = engineWith(room);

    await engine.connect(join({ canPublish: false, canSubscribe: true }), { audio: true, video: true });

    expect(room.capture).toEqual([]);
    expect(deviceErrors).toEqual([]);
    expect(localViewer()).toBe(true);
    expect(viewerEvents[0]).toEqual({ identity: LOCAL, isLocal: true, viewer: true });
  });

  test("the SFU's permissions win over the grant once connected", async () => {
    const room = stubRoom({ permissions: { canPublish: false, canSubscribe: true } });
    const { engine, localViewer } = engineWith(room);

    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: true, video: false });

    expect(localViewer()).toBe(true);
    expect(room.capture).toEqual([]);
  });

  test("the grant decides when LiveKit reports no permissions", async () => {
    const room = stubRoom();
    const { engine, localViewer } = engineWith(room);

    await engine.connect(join({ canPublish: false, canSubscribe: true }), { audio: true, video: false });

    expect(localViewer()).toBe(true);
    expect(room.capture).toEqual([]);
  });

  test("a connect cancelled mid-join leaves no viewer state behind", async () => {
    const joining = deferred();
    const room = stubRoom({
      permissions: VIEWER,
      // LiveKit applies the join response's permissions inside `room.connect`.
      connect: async (self) => {
        self.fire(RoomEvent.ParticipantPermissionsChanged, undefined, self.localParticipant);
        await joining.promise;
      },
    });
    const { engine, viewerEvents } = engineWith(room);

    const connecting = engine.connect(join({ canPublish: false, canSubscribe: true }), { audio: true, video: true });
    await Bun.sleep(0);
    await engine.disconnect();
    joining.resolve();
    await connecting;

    expect(viewerEvents.filter((event) => event.viewer)).toEqual([]);
  });

  test("a failed connect leaves no viewer state behind", async () => {
    const room = stubRoom({
      permissions: VIEWER,
      connect: async (self) => {
        self.fire(RoomEvent.ParticipantPermissionsChanged, undefined, self.localParticipant);
        throw new Error("signal connection failed");
      },
    });
    const { engine, viewerEvents } = engineWith(room);

    await expect(
      engine.connect(join({ canPublish: false, canSubscribe: true }), { audio: true, video: true }),
    ).rejects.toThrow("signal connection failed");

    expect(viewerEvents.filter((event) => event.viewer)).toEqual([]);
  });

  test("a permissions change from a superseded room touches nothing in the current call", async () => {
    const joining = deferred();
    const stale = stubRoom({ permissions: PUBLISHER, connect: async () => joining.promise });
    const current = stubRoom({ permissions: PUBLISHER });
    const { engine, viewerEvents, localViewer } = engineWith(stale, current);

    const cancelled = engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: false, video: false });
    await Bun.sleep(0);
    await engine.disconnect();
    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: true, video: false });
    current.localParticipant.trackPublications.set("TR_mic", { track: { sid: "TR_mic" } });
    const eventsBefore = viewerEvents.length;

    // The cancelled room's join response lands late and says "viewer".
    stale.localParticipant.permissions = VIEWER;
    stale.fire(RoomEvent.ParticipantPermissionsChanged, undefined, stale.localParticipant);
    await Promise.resolve();
    joining.resolve();
    await cancelled;

    expect(viewerEvents.length).toBe(eventsBefore);
    expect(localViewer()).toBe(false);
    expect(current.unpublished).toEqual([]);
  });

  test("a publisher still captures the requested media", async () => {
    const room = stubRoom({ permissions: { canPublish: true, canSubscribe: true } });
    const { engine, viewerEvents, localViewer } = engineWith(room);

    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: true, video: false });

    expect(room.capture).toEqual(["mic:true"]);
    expect(localViewer()).toBe(false);
    expect(viewerEvents.every((event) => !event.viewer)).toBe(true);
  });

  test("reports remote viewers already in the room and those who join", async () => {
    const room = stubRoom({
      permissions: { canPublish: true, canSubscribe: true },
      remotes: [{ identity: BOB, permissions: { canPublish: false, canSubscribe: true } }],
    });
    const { engine, viewerEvents } = engineWith(room);

    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: false, video: false });
    expect(viewerEvents).toContainEqual({ identity: BOB, isLocal: false, viewer: true });

    // As in livekit-client 2.26.3: `ParticipantConnected` fires before the
    // participant's info is applied, so its permissions are not known yet;
    // they arrive in the `ParticipantPermissionsChanged` that follows.
    const carol = { identity: "carol@waddle.test/web", isLocal: false, permissions: undefined as Permissions | undefined };
    room.fire(RoomEvent.ParticipantConnected, carol);
    expect(viewerEvents.at(-1)).toEqual({ identity: carol.identity, isLocal: false, viewer: false });

    carol.permissions = VIEWER;
    room.fire(RoomEvent.ParticipantPermissionsChanged, undefined, carol);
    expect(viewerEvents.at(-1)).toEqual({ identity: carol.identity, isLocal: false, viewer: true });
  });

  test("a voice grant mid-call enables publishing without starting capture", async () => {
    const room = stubRoom({ permissions: { canPublish: false, canSubscribe: true } });
    const { engine, viewerEvents, localViewer } = engineWith(room);
    await engine.connect(join({ canPublish: false, canSubscribe: true }), { audio: true, video: true });

    room.localParticipant.permissions = { canPublish: true, canSubscribe: true };
    room.fire(RoomEvent.ParticipantPermissionsChanged, undefined, room.localParticipant);

    expect(localViewer()).toBe(false);
    expect(viewerEvents.at(-1)).toEqual({ identity: LOCAL, isLocal: true, viewer: false });
    expect(room.capture).toEqual([]);

    await engine.setMicEnabled(true);
    expect(room.capture).toEqual(["mic:true"]);
  });

  test("a voice revoke mid-call releases local tracks and blocks new capture, without errors", async () => {
    const room = stubRoom({ permissions: { canPublish: true, canSubscribe: true } });
    const { engine, viewerEvents, deviceErrors, localViewer } = engineWith(room);
    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: true, video: false });
    room.localParticipant.trackPublications.set("TR_mic", { track: { sid: "TR_mic" } });

    room.localParticipant.permissions = { canPublish: false, canSubscribe: true };
    room.fire(RoomEvent.ParticipantPermissionsChanged, undefined, room.localParticipant);
    await Promise.resolve();

    expect(localViewer()).toBe(true);
    expect(viewerEvents.at(-1)).toEqual({ identity: LOCAL, isLocal: true, viewer: true });
    expect(room.unpublished).toEqual(["TR_mic"]);

    room.capture.length = 0;
    await engine.setMicEnabled(true);
    await engine.setCameraEnabled(true);
    await engine.setScreenShareEnabled(true, { audio: false });
    expect(room.capture).toEqual([]);

    // A refused publish must not surface as a device problem.
    room.fire(RoomEvent.MediaDevicesError, new Error("publish refused"), "audioinput");
    expect(deviceErrors).toEqual([]);
  });

  test("a remote voice change flips that participant's viewer state", async () => {
    const room = stubRoom({ permissions: { canPublish: true, canSubscribe: true } });
    const { engine, viewerEvents } = engineWith(room);
    await engine.connect(join({ canPublish: true, canSubscribe: true }), { audio: false, video: false });

    room.fire(RoomEvent.ParticipantPermissionsChanged, undefined, {
      identity: BOB,
      isLocal: false,
      permissions: { canPublish: false, canSubscribe: true },
    });
    expect(viewerEvents.at(-1)).toEqual({ identity: BOB, isLocal: false, viewer: true });
  });
});

describe("viewer state — engine to store wiring", () => {
  test("the call's disconnect clears every viewer", () => {
    const engine = useCallEngine().engine;
    const emit = (engine as unknown as { emit: (event: string, ...args: unknown[]) => void }).emit.bind(engine);

    emit("participantViewerChanged", { identity: LOCAL, isLocal: true, viewer: true });
    emit("participantViewerChanged", { identity: BOB, isLocal: false, viewer: true });
    expect($callLocalViewer.get()).toBe(true);
    expect($callViewerKeys.get().size).toBe(2);

    emit("disconnected", { origin: "local" });
    expect($callLocalViewer.get()).toBe(false);
    expect($callViewerKeys.get().size).toBe(0);
  });
});

describe("call controls — viewer", () => {
  test("becoming a viewer turns capture state off and drops device notices", () => {
    resetCallControls(true, true);
    $callScreenShareEnabled.set(true);
    recordMediaIssue("mic", new Error("denied"));

    setCallViewer({ identity: LOCAL, isLocal: true, viewer: true });

    expect($callMicEnabled.get()).toBe(false);
    expect($callCamEnabled.get()).toBe(false);
    expect($callScreenShareEnabled.get()).toBe(false);
    expect($callMediaIssues.get()).toEqual({ mic: null, cam: null, screen: null });
  });

  test("a viewer's toggles do nothing", async () => {
    setCallViewer({ identity: LOCAL, isLocal: true, viewer: true });

    await toggleMic();
    await toggleCam();
    await toggleScreenShare();

    expect($callMicEnabled.get()).toBe(false);
    expect($callCamEnabled.get()).toBe(false);
    expect($callScreenShareEnabled.get()).toBe(false);
    expect($callMediaIssues.get()).toEqual({ mic: null, cam: null, screen: null });
  });
});

describe("roster — viewer", () => {
  test("tags viewers, self included, by identity", () => {
    const rows = buildCallRoster({
      remoteParticipantIdentities: [BOB, "carol@waddle.test/web"],
      remoteTracks: [],
      localIdentity: LOCAL,
      localMicEnabled: false,
      localCameraEnabled: false,
      activeSpeakerIdentities: new Set<string>(),
      volumeRows: [],
      viewerKeys: new Set([LOCAL, BOB]),
    });
    expect(rows.map((row) => row.viewer)).toEqual([true, true, false]);
  });
});

const controlProps = {
  micEnabled: false,
  camEnabled: false,
  screenShareEnabled: false,
  screenShareSupported: true,
  isExpanded: true,
  participantsOpen: false,
  participantCount: 2,
  chatOpen: false,
  chatUnread: 0,
  viewMode: "gallery",
  selfViewHidden: false,
};

describe("viewer rendering", () => {
  test("a viewer's capture controls are disabled and explained", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...controlProps, viewer: true },
      import.meta.url,
    );

    expect(html).toContain('data-call-viewer-status');
    expect(html).toContain("Viewer · Listen only");
    // Each accessible name starts with the control's visible label, so a
    // speech-input user can say what they see (WCAG 2.5.3 Label in Name).
    for (const [visible, name] of [
      ["Mic", "Mic unavailable: you are a viewer"],
      ["Camera", "Camera unavailable: you are a viewer"],
      ["Share", "Share screen unavailable: you are a viewer"],
    ]) {
      const button = html.match(new RegExp(`<button[^>]*aria-label="${name}"[^>]*>[\\s\\S]*?</button>`))?.[0];
      expect(button).toBeDefined();
      expect(button).toMatch(/\saria-disabled="true"/);
      expect(button).toContain(`>${visible}</span>`);
    }
  });

  test("the viewer announcement is a visually hidden live region, not a display: contents box", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...controlProps, viewer: true },
      import.meta.url,
    );

    const region = html.match(/<span[^>]*role="status"[^>]*>([^<]*)<\/span>/);
    expect(region?.[0]).toContain('class="sr_true"');
    expect(region?.[1]).toBe("Viewer · Listen only");
  });

  test("a publisher's capture controls stay enabled", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      controlProps,
      import.meta.url,
    );

    expect(html).not.toContain("data-call-viewer-status");
    expect(html).not.toContain("you are a viewer");
    // Mic, camera and screen share are the bar's first three toggles.
    const capture = (html.match(/<button[^>]*\saria-pressed=[^>]*>/g) ?? []).slice(0, 3);
    expect(capture.length).toBe(3);
    for (const button of capture) expect(button).not.toMatch(/\saria-disabled=/);
  });

  test("the roster tags viewers and drops their device icons", async () => {
    const rows = buildCallRoster({
      remoteParticipantIdentities: [BOB],
      remoteTracks: [],
      localIdentity: LOCAL,
      localMicEnabled: true,
      localCameraEnabled: false,
      activeSpeakerIdentities: new Set<string>(),
      volumeRows: [],
      viewerKeys: new Set([BOB]),
    });
    const html = await renderVueComponent(
      "../src/components/calls/CallParticipantsPanel.vue",
      { rows },
      import.meta.url,
    );

    expect(html.match(/data-call-viewer-tag/g)?.length).toBe(1);
    expect(html).toContain('aria-label="Microphone on"');
    expect(html).not.toContain('aria-label="Microphone off"');
  });

  test("a viewer's tile carries the tag instead of a muted mic", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallTile.vue",
      {
        label: "bob",
        attachKey: "bob:camera",
        isSelf: false,
        mirrorVideo: false,
        showsPresentingGlyph: false,
        micEnabled: false,
        videoTrack: null,
        attach: () => undefined,
        viewer: true,
      },
      import.meta.url,
    );

    expect(html).toContain("data-call-viewer-tag");
    expect(html).not.toContain('aria-label="Muted"');
  });
});

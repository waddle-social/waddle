import { describe, expect, mock, test } from "bun:test";
import {
  audioCaptureDefaultsForPrefs,
  callRoomOptionsForPrefs,
  enableRequestedCapture,
  mapLiveKitConnectionQuality,
  mapLiveKitConnectionState,
  mapTrackSource,
  resolveParticipantAudioVolume,
  type CallEngineEvents,
  type ParticipantAudioVolumeStore,
  type LocalMediaTrack,
  type RemoteMediaTrack,
} from "../src/lib/calls/engine";
import { ConnectionQuality, ConnectionState, Track } from "./helpers/connected-livekit";
import { videoCodecSupport } from "../src/lib/calls/video-codec/support";
import type { MicAudioProcessing } from "../src/lib/calls/mic-audio-processing";
import type { AudioProcessingPrefs } from "../src/lib/calls/device-prefs";

function deviceError(name: string): Error {
  const err = new Error(`${name} message`);
  err.name = name;
  return err;
}

/**
 * Stub for LiveKit's LocalParticipant capture surface. Each enable can
 * be told to reject, mirroring a denied permission / missing device.
 */
function captureStub(opts: { micThrows?: Error; camThrows?: Error } = {}) {
  const calls: string[] = [];
  return {
    calls,
    async setMicrophoneEnabled(enabled: boolean) {
      calls.push(`mic:${enabled}`);
      if (opts.micThrows) throw opts.micThrows;
    },
    async setCameraEnabled(enabled: boolean) {
      calls.push(`cam:${enabled}`);
      if (opts.camThrows) throw opts.camThrows;
    },
  };
}

function screenShareStub(opts: { audioThrows?: Error } = {}) {
  const calls: Array<{ enabled: boolean; audio: boolean }> = [];
  return {
    calls,
    get isScreenShareEnabled() {
      return calls.at(-1)?.enabled ?? false;
    },
    async setScreenShareEnabled(enabled: boolean, options?: { audio?: boolean }) {
      calls.push({ enabled, audio: options?.audio ?? false });
      if (enabled && options?.audio && opts.audioThrows) throw opts.audioThrows;
    },
  };
}

// `livekit-client` reaches for browser-only globals (RTCPeerConnection,
// MediaStream, navigator.mediaDevices) at construction time. Tests run
// in bun's node-like env, so we stop at static import + structural
// assertions on the engine's public surface — connect/disconnect path
// is exercised by manual smoke tests in the browser per the call PR
// plan, and by the planned `calls_e2e` integration test on the server.
describe("call-engine module", () => {
  test("maps persisted audio processing preferences into connect-time capture defaults", () => {
    const audioProcessing: AudioProcessingPrefs = {
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    };

    expect(audioCaptureDefaultsForPrefs({ mic: "headset-mic", audioProcessing })).toEqual({
      deviceId: "headset-mic",
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    });
    expect(audioCaptureDefaultsForPrefs({ mic: null, audioProcessing })).toEqual({
      deviceId: undefined,
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    });
    expect(
      callRoomOptionsForPrefs({
        mic: "headset-mic",
        cam: "desk-cam",
        audioProcessing,
      }),
    ).toMatchObject({
      audioCaptureDefaults: {
        deviceId: "headset-mic",
        noiseSuppression: false,
        echoCancellation: false,
        autoGainControl: false,
      },
      videoCaptureDefaults: {
        deviceId: "desk-cam",
      },
    });
  });

  test("resolves participant audio volume by identity and source with default full volume", () => {
    const store: ParticipantAudioVolumeStore = {
      "bob@waddle.test/desktop:microphone": 0.3,
      "bob@waddle.test/desktop:screen_share_audio": 0.6,
    };

    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
    })).toBe(0.3);
    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "bob@waddle.test/desktop",
      source: "screen_share_audio",
    })).toBe(0.6);
    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "alice@waddle.test/web",
      source: "microphone",
    })).toBe(1);
  });

  test("resolves stored participant audio volume inside the 0-200 percent gain range", () => {
    const store: ParticipantAudioVolumeStore = {
      "alice@waddle.test/web:microphone": 3,
      "bob@waddle.test/desktop:microphone": Number.NaN,
      "carol@waddle.test/laptop:microphone": -0.5,
    };

    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "alice@waddle.test/web",
      source: "microphone",
    })).toBe(2);
    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
    })).toBe(1);
    expect(resolveParticipantAudioVolume(store, {
      participantIdentity: "carol@waddle.test/laptop",
      source: "microphone",
    })).toBe(0);
  });

  test("exports CallEngine class with the expected surface", async () => {
    const mod = await import("../src/lib/calls/engine");
    const engine = new mod.CallEngine();
    expect(typeof engine.connect).toBe("function");
    expect(typeof engine.disconnect).toBe("function");
    expect(typeof engine.setMicEnabled).toBe("function");
    expect(typeof engine.setCameraEnabled).toBe("function");
    expect(typeof engine.setScreenShareEnabled).toBe("function");
    expect(typeof engine.on).toBe("function");
    // `localIdentity` is a getter, so it appears as a value when the
    // class isn't connected (returns null pre-connect). Just check
    // it doesn't throw — anything more requires a live Room.
    expect(engine.localIdentity).toBeNull();
    expect(engine.screenShareEnabled).toBe(false);
  });

  test("on() returns an unsubscribe handle that detaches the listener", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    let calls = 0;
    const handler: CallEngineEvents["disconnected"] = () => {
      calls += 1;
    };
    const off = engine.on("disconnected", handler);
    off();
    expect(typeof off).toBe("function");
    expect(calls).toBe(0);
  });

  test("on() supports the new local-track events parallel to the remote ones", async () => {
    // Regression guard: the CallOverlay self-preview tile depends on
    // `localTrackPublished` / `localTrackUnpublished` events being
    // first-class on the engine surface, not just on the underlying
    // LiveKit Room. If a refactor drops them from `listeners`, the
    // `engine.on(...)` registration in `use-call-engine` would
    // silently no-op and the user would never see their own camera.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    expect(typeof engine.on("localTrackPublished", () => {})).toBe("function");
    expect(typeof engine.on("localTrackUnpublished", () => {})).toBe("function");
  });

  test("on() supports the active-speakers event so the Gallery highlight can subscribe", async () => {
    // Regression guard: the active-speaker highlight subscribes to
    // `activeSpeakersChanged` in `use-call-engine`. `on()` indexes the
    // per-event `listeners` record, so a new `CallEngineEvents` key that is
    // missing from that record makes `.on(...)` throw at runtime (the bind
    // would silently never fire otherwise). Keep them in lockstep.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    expect(typeof engine.on("activeSpeakersChanged", () => {})).toBe("function");
  });

  test("connected is true only while the engine holds a LiveKit room (#2533)", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    expect(engine.connected).toBe(false);

    // The room is held from a successful connect until LiveKit or the user
    // disconnects, including across LiveKit's own reconnect attempts.
    const held = engine as unknown as { room: object | null };
    held.room = {};
    expect(engine.connected).toBe(true);

    held.room = null;
    expect(engine.connected).toBe(false);
  });

  test("audio playback status exposes blocked state and resume calls LiveKit startAudio", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const statuses: boolean[] = [];
    let startAudioCalls = 0;
    engine.on("audioPlaybackStatusChanged", (canPlaybackAudio) => {
      statuses.push(canPlaybackAudio);
    });
    const stub = {
      get canPlaybackAudio() {
        return statuses.at(-1) ?? true;
      },
      async startAudio() {
        startAudioCalls += 1;
      },
    };
    (engine as unknown as { room: typeof stub }).room = stub;

    (
      engine as unknown as {
        handleAudioPlaybackStatusChanged: (canPlaybackAudio: boolean) => void;
      }
    ).handleAudioPlaybackStatusChanged(false);
    expect(engine.canPlaybackAudio).toBe(false);

    await engine.startAudio();
    (
      engine as unknown as {
        handleAudioPlaybackStatusChanged: (canPlaybackAudio: boolean) => void;
      }
    ).handleAudioPlaybackStatusChanged(true);

    expect(startAudioCalls).toBe(1);
    expect(statuses).toEqual([false, true]);
    expect(engine.canPlaybackAudio).toBe(true);
  });

  test("RemoteMediaTrack discriminates audio vs video by `kind`", () => {
    // Pure type-level assertion: the field is a "audio" | "video"
    // literal union, so a switch covers both arms exhaustively.
    const classify = (t: RemoteMediaTrack["kind"]): string => {
      switch (t) {
        case "audio":
          return "a";
        case "video":
          return "v";
      }
    };
    expect(classify("audio")).toBe("a");
    expect(classify("video")).toBe("v");
  });

  test("disconnect() emits the synthetic 'disconnected' event so subscribers drain stale caches", async () => {
    // Regression guard for the "I see myself twice on rejoin" bug:
    // `engine.disconnect()` unregisters the LiveKit `Disconnected`
    // listener before awaiting `room.disconnect()`, so the real event
    // never reaches our handler. We compensate with a synthetic emit
    // at the top of `disconnect()`. Without it, `useCallEngine` would
    // never clear its `localTracks` / `remoteTracks` refs and the
    // next call's tiles would inherit stale entries.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    let disconnects = 0;
    engine.on("disconnected", () => {
      disconnects += 1;
    });
    // Inject a minimal Room stub matching the surface `disconnect()`
    // touches. `livekit-client`'s real `Room` needs browser globals.
    const stub = {
      off: () => stub,
      disconnect: async () => undefined,
    };
    (engine as unknown as { room: typeof stub }).room = stub;
    await engine.disconnect();
    expect(disconnects).toBe(1);
  });

  test("disconnect() stops an attached mic noise processor so its capture clone is released", async () => {
    // The noise processor holds a private clone of the capture track that keeps
    // the input device live; it is freed only in the processor's destroy(). We
    // stop it explicitly on disconnect so an erroring/partial room.disconnect()
    // can't leave the mic (and its indicator) on until GC.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    let stopped = 0;
    const micTrack = {
      getProcessor: () => ({ name: "waddle-ai-noise-filter:rnnoise" }),
      stopProcessor: async () => {
        stopped += 1;
      },
    };
    const stub = {
      off: () => stub,
      disconnect: async () => undefined,
      localParticipant: { getTrackPublication: () => ({ track: micTrack }) },
    };
    (engine as unknown as { room: typeof stub }).room = stub;
    await engine.disconnect();
    expect(stopped).toBe(1);
  });

  test("disconnect() does not call stopProcessor when no model is attached", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    let stopped = 0;
    const micTrack = {
      getProcessor: () => undefined,
      stopProcessor: async () => {
        stopped += 1;
      },
    };
    const stub = {
      off: () => stub,
      disconnect: async () => undefined,
      localParticipant: { getTrackPublication: () => ({ track: micTrack }) },
    };
    (engine as unknown as { room: typeof stub }).room = stub;
    await engine.disconnect();
    expect(stopped).toBe(0);
  });

  test("disconnect() is a no-op when no room was connected", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    let disconnects = 0;
    engine.on("disconnected", () => {
      disconnects += 1;
    });
    await engine.disconnect();
    expect(disconnects).toBe(0);
  });

  test("LocalMediaTrack mirrors RemoteMediaTrack's shape so one tile component renders both", () => {
    // The overlay's `Tile.videoTrack` accepts either side via a
    // duck-typed `attach`/`detach` callback. This assertion is a
    // compile-time check that the two types stay structurally
    // assignable on the fields the renderer touches; if they ever
    // diverge, the per-tile branch logic would have to grow.
    const classify = (t: LocalMediaTrack["kind"]): string => {
      switch (t) {
        case "audio":
          return "a";
        case "video":
          return "v";
      }
    };
    expect(classify("audio")).toBe("a");
    expect(classify("video")).toBe("v");
  });

  test("maps every LiveKit publication source into the typed call source union", () => {
    expect(mapTrackSource(Track.Source.Camera)).toBe("camera");
    expect(mapTrackSource(Track.Source.Microphone)).toBe("microphone");
    expect(mapTrackSource(Track.Source.ScreenShare)).toBe("screen_share");
    expect(mapTrackSource(Track.Source.ScreenShareAudio)).toBe("screen_share_audio");
    expect(mapTrackSource(Track.Source.Unknown, "video")).toBe("camera");
    expect(mapTrackSource(Track.Source.Unknown, "audio")).toBe("microphone");
  });

  test("media track descriptors carry a typed source separate from kind", () => {
    const remote: Pick<RemoteMediaTrack, "kind" | "source"> = {
      kind: "video",
      source: "screen_share",
    };
    const local: Pick<LocalMediaTrack, "kind" | "source"> = {
      kind: "audio",
      source: "screen_share_audio",
    };
    expect(remote.source).toBe("screen_share");
    expect(local.source).toBe("screen_share_audio");
  });

  test("setScreenShareEnabled delegates video-only requests to LiveKit", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const participant = screenShareStub();
    (engine as unknown as { room: unknown }).room = { localParticipant: participant };
    await engine.setScreenShareEnabled(true, { audio: false });
    expect(participant.calls).toEqual([{ enabled: true, audio: false }]);
    expect(engine.screenShareEnabled).toBe(true);
  });

  test.each([
    "OverconstrainedError",
    "ConstraintNotSatisfiedError",
    "NotSupportedError",
  ])("setScreenShareEnabled degrades %s screen audio failure to video-only share", async (errorName) => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const participant = screenShareStub({ audioThrows: deviceError(errorName) });
    (engine as unknown as { room: unknown }).room = { localParticipant: participant };
    await engine.setScreenShareEnabled(true, { audio: true });
    expect(participant.calls).toEqual([
      { enabled: true, audio: true },
      { enabled: true, audio: false },
    ]);
    expect(engine.screenShareEnabled).toBe(true);
  });

  test("setScreenShareEnabled does not mask unrelated LiveKit failures as screen-audio fallback", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const participant = screenShareStub({ audioThrows: deviceError("TypeError") });
    (engine as unknown as { room: unknown }).room = { localParticipant: participant };
    await expect(engine.setScreenShareEnabled(true, { audio: true })).rejects.toHaveProperty("name", "TypeError");
    expect(participant.calls).toEqual([{ enabled: true, audio: true }]);
  });

  test("track subscription re-applies the stored participant audio volume", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setVolume = mock(() => undefined);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.3,
    });

    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic-2",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    expect(setVolume).toHaveBeenCalledWith(0.3);
  });

  test("track subscription keeps microphone and screen-share audio volumes independent", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setMicVolume = mock(() => undefined);
    const setShareVolume = mock(() => undefined);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.3,
    });
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "screen_share_audio",
      volume: 0.6,
    });
    const { handleTrackSubscribed } = engine as unknown as {
      handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
    };

    handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume: setMicVolume,
      },
      {
        trackSid: "bob-mic",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );
    handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume: setShareVolume,
      },
      {
        trackSid: "bob-share-audio",
        source: Track.Source.ScreenShareAudio,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    expect(setMicVolume).toHaveBeenCalledWith(0.3);
    expect(setShareVolume).toHaveBeenCalledWith(0.6);
  });

  test("setting participant audio volume updates currently subscribed tracks", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setVolume = mock(() => undefined);
    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.25,
    });

    expect(setVolume).toHaveBeenLastCalledWith(0.25);
  });

  test("participant audio volume is clamped before storing and applying", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setVolume = mock(() => undefined);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 30,
    });
    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    expect(setVolume).toHaveBeenCalledWith(2);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: -1,
    });
    expect(setVolume).toHaveBeenLastCalledWith(0);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: Number.NaN,
    });
    expect(setVolume).toHaveBeenLastCalledWith(1);
  });

  test("participant disconnect drops stale subscribed audio track references", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setVolume = mock(() => undefined);
    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );
    (
      engine as unknown as {
        handleParticipantDisconnected: (participant: unknown) => void;
      }
    ).handleParticipantDisconnected({ identity: "bob@waddle.test/desktop" });

    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.25,
    });

    expect(setVolume).not.toHaveBeenLastCalledWith(0.25);
  });

  test("participant disconnect only drops exact identity audio track references", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const disconnectedSetVolume = mock(() => undefined);
    const activeSetVolume = mock(() => undefined);
    const { handleTrackSubscribed, handleParticipantDisconnected } = engine as unknown as {
      handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      handleParticipantDisconnected: (participant: unknown) => void;
    };
    handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume: disconnectedSetVolume,
      },
      {
        trackSid: "alice-app-mic",
        source: Track.Source.Microphone,
      },
      { identity: "alice@waddle.test/app" },
    );
    handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume: activeSetVolume,
      },
      {
        trackSid: "alice-app-phone-mic",
        source: Track.Source.Microphone,
      },
      { identity: "alice@waddle.test/app:phone" },
    );

    handleParticipantDisconnected({ identity: "alice@waddle.test/app" });
    engine.setParticipantAudioVolume({
      participantIdentity: "alice@waddle.test/app:phone",
      source: "microphone",
      volume: 0.25,
    });
    engine.setParticipantAudioVolume({
      participantIdentity: "alice@waddle.test/app",
      source: "microphone",
      volume: 0.4,
    });

    expect(activeSetVolume).toHaveBeenLastCalledWith(0.25);
    expect(disconnectedSetVolume).not.toHaveBeenLastCalledWith(0.4);
  });

  test("disconnect clears stored participant audio volumes for the next call", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const stubRoom = {
      off: () => stubRoom,
      disconnect: async () => undefined,
    };
    const setVolume = mock(() => undefined);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.3,
    });
    (engine as unknown as { room: typeof stubRoom }).room = stubRoom;

    await engine.disconnect();
    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic-next-call",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    expect(setVolume).toHaveBeenCalledWith(1);
  });

  test("disconnect without a room does not clear pre-connected participant audio volumes", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const setVolume = mock(() => undefined);
    engine.setParticipantAudioVolume({
      participantIdentity: "bob@waddle.test/desktop",
      source: "microphone",
      volume: 0.3,
    });

    await engine.disconnect();
    (
      engine as unknown as {
        handleTrackSubscribed: (track: unknown, publication: unknown, participant: unknown) => void;
      }
    ).handleTrackSubscribed(
      {
        kind: Track.Kind.Audio,
        setVolume,
      },
      {
        trackSid: "bob-mic",
        source: Track.Source.Microphone,
      },
      { identity: "bob@waddle.test/desktop" },
    );

    expect(setVolume).toHaveBeenCalledWith(0.3);
  });
});

describe("enableRequestedCapture — best-effort, never ejects", () => {
  // Publish options are irrelevant to the best-effort guarantees here; any
  // typed bundle satisfies the (now required) parameter.
  const cameraPlan = {
    capture: { resolution: { width: 1280, height: 720, frameRate: 30 } },
    publish: { degradationPreference: "maintain-framerate" as const },
  };
  const audioOpts = { audioPreset: { maxBitrate: 64_000 }, red: true, dtx: true, forceStereo: false };
  const publish = { audio: audioOpts, camera: cameraPlan };

  test("enables both tracks when capture succeeds", async () => {
    const stub = captureStub();
    const errors: string[] = [];
    await enableRequestedCapture(stub, { audio: true, video: true }, (s) => errors.push(s), publish);
    expect(stub.calls).toEqual(["mic:true", "cam:true"]);
    expect(errors).toEqual([]);
  });

  test("a denied mic does NOT throw and still attempts the camera", async () => {
    // The headline guarantee: a capture failure must not reject, or the
    // CallOverlay watcher would tear the joined call down ("ejected").
    const stub = captureStub({ micThrows: deviceError("NotAllowedError") });
    const seen: Array<{ source: string; name: string }> = [];
    await enableRequestedCapture(stub, { audio: true, video: true }, (source, error) => {
      seen.push({ source, name: (error as Error).name });
    }, publish);
    expect(stub.calls).toEqual(["mic:true", "cam:true"]); // camera still attempted
    expect(seen).toEqual([{ source: "audio", name: "NotAllowedError" }]);
  });

  test("a missing camera reports only video and leaves the mic untouched", async () => {
    const stub = captureStub({ camThrows: deviceError("NotFoundError") });
    const seen: string[] = [];
    await enableRequestedCapture(stub, { audio: true, video: true }, (source) => seen.push(source), publish);
    expect(seen).toEqual(["video"]);
  });

  test("NO working device at all (both denied) resolves without throwing", async () => {
    // The literal "join without any working device" case.
    const stub = captureStub({
      micThrows: deviceError("NotAllowedError"),
      camThrows: deviceError("NotFoundError"),
    });
    const seen: string[] = [];
    await expect(
      enableRequestedCapture(stub, { audio: true, video: true }, (source) => seen.push(source), publish),
    ).resolves.toBeUndefined();
    expect(seen).toEqual(["audio", "video"]);
  });

  test("audio-only call never touches the camera", async () => {
    const stub = captureStub({ camThrows: deviceError("NotFoundError") });
    const seen: string[] = [];
    await enableRequestedCapture(stub, { audio: true, video: false }, (source) => seen.push(source), publish);
    expect(stub.calls).toEqual(["mic:true"]);
    expect(seen).toEqual([]);
  });
});

/**
 * Inject a minimal Room stub whose local mic publication reports the
 * given `getSettings()` (or no publication at all, for the no-mic
 * path). Mirrors how the other engine tests stub `room` to avoid
 * `livekit-client`'s browser-only `Room`.
 */
function micRoomStub(
  settings: MediaTrackSettings | null,
  opts: {
    readyState?: MediaStreamTrackState;
    isMuted?: boolean;
    restartTrack?: (constraints: unknown) => Promise<void>;
  } = {},
) {
  const { readyState = "live", isMuted = false, restartTrack } = opts;
  const publication =
    settings === null
      ? undefined
      : {
          isMuted,
          source: Track.Source.Microphone,
          track: { mediaStreamTrack: { readyState, getSettings: () => settings }, restartTrack },
        };
  return {
    localParticipant: {
      getTrackPublication: (source: Track.Source) =>
        source === Track.Source.Microphone ? publication : undefined,
    },
  };
}

function publishMic(engine: unknown): void {
  (
    engine as {
      handleLocalTrackPublished: (publication: unknown, participant: unknown) => void;
    }
  ).handleLocalTrackPublished(
    { track: {}, kind: Track.Kind.Audio, trackSid: "self-mic", source: Track.Source.Microphone },
    { identity: "me@waddle.test/web" },
  );
}

describe("call-engine — verifies applied mic audio processing", () => {
  test("mic publish emits the applied noise/echo/gain trio read from getSettings", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub({
      noiseSuppression: true,
      echoCancellation: true,
      autoGainControl: false,
    } as MediaTrackSettings);

    publishMic(engine);

    expect(events).toEqual([
      {
        kind: "active",
        noiseSuppression: "on",
        echoCancellation: "on",
        autoGainControl: "off",
      },
    ]);
  });

  test("a browser that omits a constraint reports it as unknown, not off", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub({
      noiseSuppression: true,
      // echoCancellation + autoGainControl absent → unknown
    } as MediaTrackSettings);

    publishMic(engine);

    expect(events.at(-1)).toEqual({
      kind: "active",
      noiseSuppression: "on",
      echoCancellation: "unknown",
      autoGainControl: "unknown",
    });
  });

  test("publishing a non-mic track (camera) does not emit a mic-processing change", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub(null);

    (
      engine as unknown as {
        handleLocalTrackPublished: (publication: unknown, participant: unknown) => void;
      }
    ).handleLocalTrackPublished(
      { track: {}, kind: Track.Kind.Video, trackSid: "self-cam", source: Track.Source.Camera },
      { identity: "me@waddle.test/web" },
    );

    expect(events).toEqual([]);
  });

  test("mic unpublish falls back to no-mic instead of a stale trio", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    // No mic publication present once unpublished.
    (engine as unknown as { room: unknown }).room = micRoomStub(null);

    (
      engine as unknown as {
        handleLocalTrackUnpublished: (publication: unknown, participant: unknown) => void;
      }
    ).handleLocalTrackUnpublished(
      { track: {}, kind: Track.Kind.Audio, trackSid: "self-mic", source: Track.Source.Microphone },
      { identity: "me@waddle.test/web" },
    );

    expect(events.at(-1)).toEqual({ kind: "no-mic" });
  });

  test("mic unpublish with an already-detached track still falls back to no-mic", async () => {
    // Regression: LiveKit can fire LocalTrackUnpublished with
    // `publication.track` already cleared (underlying MediaStreamTrack
    // ended first). The mic-processing reset must NOT be gated behind the
    // track-dependent guard, or the indicator holds a stale active trio.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const processing: MicAudioProcessing[] = [];
    const unpublished: unknown[] = [];
    engine.on("micAudioProcessingChanged", (state) => processing.push(state));
    engine.on("localTrackUnpublished", (track) => unpublished.push(track));
    // getTrackPublication no longer returns a mic publication.
    (engine as unknown as { room: unknown }).room = micRoomStub(null);

    (
      engine as unknown as {
        handleLocalTrackUnpublished: (publication: unknown, participant: unknown) => void;
      }
    ).handleLocalTrackUnpublished(
      {
        track: undefined,
        kind: Track.Kind.Audio,
        trackSid: "self-mic",
        source: Track.Source.Microphone,
      },
      { identity: "me@waddle.test/web" },
    );

    // The mic-processing reset fired despite the missing track…
    expect(processing.at(-1)).toEqual({ kind: "no-mic" });
    // …while the track-dependent localTrackUnpublished event did not.
    expect(unpublished).toEqual([]);
  });

  test("a track that has ended (e.g. device unplugged) reads as no-mic", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub(
      { noiseSuppression: true } as MediaTrackSettings,
      { readyState: "ended" },
    );
    (engine as unknown as {
      handleActiveDeviceChanged: (kind: MediaDeviceKind) => void;
    }).handleActiveDeviceChanged("audioinput");
    expect(events.at(-1)).toEqual({ kind: "no-mic" });
  });

  test("muting the local mic falls back to no-mic; unmuting restores the trio", async () => {
    // The common case: LiveKit's default `stopMicTrackOnMute: false`
    // leaves the muted track `live` and published, so without the mute
    // listener + `isMuted` guard the indicator would show a stale trio
    // for a mic that isn't capturing.
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    const handle = (
      engine as unknown as {
        handleTrackMuteChanged: (publication: unknown, participant: unknown) => void;
      }
    ).handleTrackMuteChanged;

    (engine as unknown as { room: unknown }).room = micRoomStub(
      { noiseSuppression: true } as MediaTrackSettings,
      { isMuted: true },
    );
    handle({ source: Track.Source.Microphone }, { isLocal: true });
    expect(events.at(-1)).toEqual({ kind: "no-mic" });

    (engine as unknown as { room: unknown }).room = micRoomStub(
      { noiseSuppression: true } as MediaTrackSettings,
      { isMuted: false },
    );
    handle({ source: Track.Source.Microphone }, { isLocal: true });
    expect(events.at(-1)).toEqual({
      kind: "active",
      noiseSuppression: "on",
      echoCancellation: "unknown",
      autoGainControl: "unknown",
    });
  });

  test("a remote participant's mute (or a local non-mic mute) is ignored", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub({
      noiseSuppression: true,
    } as MediaTrackSettings);
    const handle = (
      engine as unknown as {
        handleTrackMuteChanged: (publication: unknown, participant: unknown) => void;
      }
    ).handleTrackMuteChanged;

    handle({ source: Track.Source.Microphone }, { isLocal: false });
    handle({ source: Track.Source.ScreenShareAudio }, { isLocal: true });
    expect(events).toEqual([]);
  });

  test("a mid-call mic device switch recomputes; a camera/speaker switch does not", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub({
      noiseSuppression: false,
    } as MediaTrackSettings);
    const handle = (engine as unknown as {
      handleActiveDeviceChanged: (kind: MediaDeviceKind) => void;
    }).handleActiveDeviceChanged;

    handle("videoinput");
    handle("audiooutput");
    expect(events).toEqual([]);

    handle("audioinput");
    expect(events).toEqual([
      {
        kind: "active",
        noiseSuppression: "off",
        echoCancellation: "unknown",
        autoGainControl: "unknown",
      },
    ]);
  });

  test("a mid-call audio processing change restarts the active mic track in place", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const restarts: unknown[] = [];
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as { room: unknown }).room = micRoomStub(
      {
        deviceId: "headset-mic",
        noiseSuppression: false,
        echoCancellation: false,
        autoGainControl: false,
      } as MediaTrackSettings,
      {
        restartTrack: async (constraints: unknown) => {
          restarts.push(constraints);
        },
      },
    );

    await engine.setAudioProcessing({
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    });

    expect(restarts).toEqual([
      {
        noiseSuppression: false,
        echoCancellation: false,
        autoGainControl: false,
        deviceId: "headset-mic",
      },
    ]);
    expect(events.at(-1)).toEqual({
      kind: "active",
      noiseSuppression: "off",
      echoCancellation: "off",
      autoGainControl: "off",
    });
  });

  test("an audio processing change with no room or no active mic is a safe no-op", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    await engine.setAudioProcessing({
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    });
    (engine as unknown as { room: unknown }).room = micRoomStub(null);
    await engine.setAudioProcessing({
      noiseSuppression: true,
      echoCancellation: true,
      autoGainControl: true,
    });
  });

  test("an audio processing change with a muted mic is a safe no-op", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const restarts: unknown[] = [];
    (engine as unknown as { room: unknown }).room = micRoomStub(
      { noiseSuppression: true } as MediaTrackSettings,
      {
        isMuted: true,
        restartTrack: async (constraints: unknown) => {
          restarts.push(constraints);
        },
      },
    );

    await engine.setAudioProcessing({
      noiseSuppression: false,
      echoCancellation: false,
      autoGainControl: false,
    });

    expect(restarts).toEqual([]);
  });

  test("a device change with no connected room emits no-mic, not a crash", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: MicAudioProcessing[] = [];
    engine.on("micAudioProcessingChanged", (state) => events.push(state));
    (engine as unknown as {
      handleActiveDeviceChanged: (kind: MediaDeviceKind) => void;
    }).handleActiveDeviceChanged("audioinput");
    expect(events).toEqual([{ kind: "no-mic" }]);
  });

  test("on() exposes micAudioProcessingChanged as a first-class engine event", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    expect(typeof engine.on("micAudioProcessingChanged", () => {})).toBe("function");
  });
});

describe("call-engine — camera capture ceiling + per-source degradation", () => {
  function videoRoomStub() {
    const camera: Array<{ enabled: boolean; options: unknown; publishOptions: unknown }> = [];
    return {
      camera,
      room: {
        localParticipant: {
          async setCameraEnabled(enabled: boolean, options?: unknown, publishOptions?: unknown) {
            camera.push({ enabled, options, publishOptions });
          },
        },
      },
    };
  }

  test("setCameraEnabled caps capture at 720p with maintain-framerate; no codec forced when the probe reports none", async () => {
    // `new CallEngine()` in bun's node env has no RTCRtpSender, so the probe
    // reports no codecs — the camera is still capped at 720p and sheds
    // resolution under pressure, but no codec is forced (LiveKit picks).
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const stub = videoRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;
    await engine.setCameraEnabled(true);
    expect(stub.camera).toEqual([
      {
        enabled: true,
        options: { resolution: { width: 1280, height: 720, frameRate: 30 } },
        publishOptions: {
          videoEncoding: { maxBitrate: 1_700_000, maxFramerate: 30 },
          degradationPreference: "maintain-framerate",
        },
      },
    ]);
  });

  test("setCameraEnabled forwards the VP9 + L3T3 720p plan to the SDK on a capable device", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const capable = videoCodecSupport({
      encode: ["video/vp8", "video/vp9"],
      decode: ["video/vp8", "video/vp9"],
    });
    const engine = new CallEngine({ videoCodecSupport: capable });
    const stub = videoRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;
    await engine.setCameraEnabled(true);
    expect(stub.camera).toHaveLength(1);
    const [call] = stub.camera;
    expect(call?.options).toEqual({ resolution: { width: 1280, height: 720, frameRate: 30 } });
    expect(call?.publishOptions).toMatchObject({ videoCodec: "vp9", scalabilityMode: "L3T3" });
  });

  test("setCameraEnabled forwards the VP8 720p fallback on a VP9-incapable device (iOS)", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const incapable = videoCodecSupport({ encode: ["video/vp8"], decode: ["video/vp8"] });
    const engine = new CallEngine({ videoCodecSupport: incapable });
    const stub = videoRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;
    await engine.setCameraEnabled(true);
    const [call] = stub.camera;
    expect(call?.options).toEqual({ resolution: { width: 1280, height: 720, frameRate: 30 } });
    expect(call?.publishOptions).toMatchObject({ videoCodec: "vp8" });
    expect(call?.publishOptions).not.toHaveProperty("scalabilityMode");
  });

  test("enableRequestedCapture forwards both the camera capture cap and publish options it is given", async () => {
    const camera: Array<{ enabled: boolean; options: unknown; publishOptions: unknown }> = [];
    const stub = {
      async setMicrophoneEnabled() {},
      async setCameraEnabled(enabled: boolean, options?: unknown, publishOptions?: unknown) {
        camera.push({ enabled, options, publishOptions });
      },
    };
    const cameraPlan = {
      capture: { resolution: { width: 1280, height: 720, frameRate: 30 } },
      publish: { videoCodec: "vp9" as const, degradationPreference: "maintain-framerate" as const },
    };
    await enableRequestedCapture(
      stub,
      { audio: false, video: true },
      () => {},
      { audio: {}, camera: cameraPlan },
    );
    expect(camera).toEqual([
      { enabled: true, options: cameraPlan.capture, publishOptions: cameraPlan.publish },
    ]);
  });
});

describe("call-engine — Opus voice-clarity audio publish profile (#998)", () => {
  function micRoomStub() {
    const mic: Array<{ enabled: boolean; options: unknown; publishOptions: unknown }> = [];
    return {
      mic,
      room: {
        localParticipant: {
          async setMicrophoneEnabled(enabled: boolean, options?: unknown, publishOptions?: unknown) {
            mic.push({ enabled, options, publishOptions });
          },
        },
      },
    };
  }

  test("setMicEnabled publishes the mic with ~64k mono Opus, RED + DTX on", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const stub = micRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;

    await engine.setMicEnabled(true);

    expect(stub.mic).toHaveLength(1);
    expect(stub.mic[0]?.enabled).toBe(true);
    expect(stub.mic[0]?.publishOptions).toMatchObject({
      audioPreset: { maxBitrate: 64_000 },
      red: true,
      dtx: true,
      forceStereo: false,
    });
  });

  test("enableRequestedCapture forwards the audio publish options to the mic", async () => {
    const mic: Array<{ enabled: boolean; publishOptions: unknown }> = [];
    const stub = {
      async setMicrophoneEnabled(enabled: boolean, _options?: unknown, publishOptions?: unknown) {
        mic.push({ enabled, publishOptions });
      },
      async setCameraEnabled() {},
    };
    const audioPublishOpts = { audioPreset: { maxBitrate: 64_000 }, red: true, dtx: true, forceStereo: false };
    await enableRequestedCapture(
      stub,
      { audio: true, video: false },
      () => {},
      { audio: audioPublishOpts, camera: { capture: { resolution: { width: 1280, height: 720 } }, publish: {} } },
    );
    expect(mic).toEqual([{ enabled: true, publishOptions: audioPublishOpts }]);
  });
});

describe("call-engine — forwards the codec publish plan to the SDK", () => {
  function videoRoomStub(opts: { audioThrows?: Error } = {}) {
    const screen: Array<{ enabled: boolean; options: { audio?: boolean }; publishOptions: unknown }> = [];
    return {
      screen,
      room: {
        localParticipant: {
          async setScreenShareEnabled(
            enabled: boolean,
            options?: { audio?: boolean },
            publishOptions?: unknown,
          ) {
            screen.push({ enabled, options: options ?? {}, publishOptions });
            if (enabled && options?.audio && opts.audioThrows) throw opts.audioThrows;
          },
        },
      },
    };
  }
  const support = (encode: string[], decode: string[]) => videoCodecSupport({ encode, decode });
  const capable = support(["video/vp8", "video/vp9"], ["video/vp8", "video/vp9"]);
  const incapable = support(["video/vp8"], ["video/vp8"]);

  test("a VP9-capable device forwards VP9 + SVC + VP8 backup and a 1440p/detail capture", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine({ videoCodecSupport: capable });
    const stub = videoRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;

    await engine.setScreenShareEnabled(true, { audio: false });

    expect(stub.screen).toHaveLength(1);
    expect(stub.screen[0]?.publishOptions).toMatchObject({
      videoCodec: "vp9",
      scalabilityMode: "L1T3",
      backupCodec: { codec: "vp8" },
      screenShareEncoding: { maxBitrate: 5_000_000 },
      degradationPreference: "maintain-resolution",
    });
    expect(stub.screen[0]?.options).toMatchObject({
      audio: false,
      contentHint: "detail",
      resolution: { height: 1440 },
    });
  });

  test("an incapable device forwards VP8 with no SVC/backup at the same raised ceiling", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine({ videoCodecSupport: incapable });
    const stub = videoRoomStub();
    (engine as unknown as { room: unknown }).room = stub.room;

    await engine.setScreenShareEnabled(true, { audio: false });

    const publishOptions = stub.screen[0]?.publishOptions as Record<string, unknown>;
    expect(publishOptions).toMatchObject({
      videoCodec: "vp8",
      screenShareEncoding: { maxBitrate: 5_000_000 },
      degradationPreference: "maintain-resolution",
    });
    expect(publishOptions.scalabilityMode).toBeUndefined();
    expect(publishOptions.backupCodec).toBeUndefined();
  });

  test("the screen-audio-unsupported fallback retry still forwards the full codec plan", async () => {
    // Regression guard: when screen-share audio is unsupported the engine
    // retries video-only. That retry MUST carry the same VP9 publish plan and
    // 1440p/detail capture — otherwise the fallback would silently run at
    // LiveKit's defaults (VP8, 1080p, no SVC).
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine({ videoCodecSupport: capable });
    const stub = videoRoomStub({ audioThrows: deviceError("NotSupportedError") });
    (engine as unknown as { room: unknown }).room = stub.room;

    await engine.setScreenShareEnabled(true, { audio: true });

    expect(stub.screen).toHaveLength(2);
    expect(stub.screen[1]?.options).toMatchObject({ audio: false, contentHint: "detail" });
    expect(stub.screen[1]?.publishOptions).toMatchObject({
      videoCodec: "vp9",
      scalabilityMode: "L1T3",
      screenShareEncoding: { maxBitrate: 5_000_000 },
      degradationPreference: "maintain-resolution",
    });
  });
});

describe("call-engine — self connection quality", () => {
  test("maps every LiveKit ConnectionQuality into the domain union", () => {
    expect(mapLiveKitConnectionQuality(ConnectionQuality.Excellent)).toBe("excellent");
    expect(mapLiveKitConnectionQuality(ConnectionQuality.Good)).toBe("good");
    expect(mapLiveKitConnectionQuality(ConnectionQuality.Poor)).toBe("poor");
    expect(mapLiveKitConnectionQuality(ConnectionQuality.Lost)).toBe("lost");
    expect(mapLiveKitConnectionQuality(ConnectionQuality.Unknown)).toBe("unknown");
  });

  test("collapses ICE and signal reconnection into a single reconnecting phase", () => {
    expect(mapLiveKitConnectionState(ConnectionState.Connected)).toBe("connected");
    expect(mapLiveKitConnectionState(ConnectionState.Reconnecting)).toBe("reconnecting");
    expect(mapLiveKitConnectionState(ConnectionState.SignalReconnecting)).toBe("reconnecting");
    expect(mapLiveKitConnectionState(ConnectionState.Connecting)).toBe("disconnected");
    expect(mapLiveKitConnectionState(ConnectionState.Disconnected)).toBe("disconnected");
  });

  test("only the LOCAL participant's quality drives the self indicator", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const events: string[] = [];
    engine.on("connectionQualityChanged", (q) => events.push(q));
    const handle = (
      engine as unknown as {
        handleConnectionQualityChanged: (q: ConnectionQuality, p: { isLocal: boolean }) => void;
      }
    ).handleConnectionQualityChanged;

    handle(ConnectionQuality.Excellent, { isLocal: true });
    handle(ConnectionQuality.Poor, { isLocal: false }); // remote — ignored
    expect(events).toEqual(["excellent"]);
  });

  test("connection state changes emit the mapped transport phase", async () => {
    const { CallEngine } = await import("../src/lib/calls/engine");
    const engine = new CallEngine();
    const phases: string[] = [];
    engine.on("connectionPhaseChanged", (p) => phases.push(p));
    (
      engine as unknown as {
        handleConnectionStateChanged: (s: ConnectionState) => void;
      }
    ).handleConnectionStateChanged(ConnectionState.Reconnecting);
    expect(phases).toEqual(["reconnecting"]);
  });
});

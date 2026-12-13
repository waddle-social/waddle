import { afterEach, describe, expect, test } from "bun:test";
import { RoomEvent, Track } from "./helpers/connected-livekit";
import { CallEngine, type RemoteMediaTrack } from "../src/lib/calls/engine";
import { useCallEngine } from "../src/lib/calls/use-call-engine";
import { $callMicEnabled, resetCallControls, toggleMic } from "../src/lib/calls/call-controls";
import { buildCallRoster } from "../src/lib/calls/call-roster";
import { buildCallTiles } from "../src/lib/calls/call-tiles";
import { $callState, clearCallState } from "../src/lib/calls/call-store";

const fakeTrack = {} as never;

type RoomHandler = (...args: unknown[]) => void;

function createFakeRoom() {
  const handlers = new Map<string, Set<RoomHandler>>();
  const setMicrophoneCalls: boolean[] = [];
  return {
    setMicrophoneCalls,
    localParticipant: {
      identity: "bob@example.com/web",
      isLocal: true,
      getTrackPublication: () => undefined,
      async setMicrophoneEnabled(enabled: boolean) {
        setMicrophoneCalls.push(enabled);
      },
    },
    on(event: string, cb: RoomHandler) {
      let set = handlers.get(event);
      if (!set) {
        set = new Set();
        handlers.set(event, set);
      }
      set.add(cb);
    },
    off(event: string, cb: RoomHandler) {
      handlers.get(event)?.delete(cb);
    },
    emit(event: string, ...args: unknown[]) {
      for (const cb of handlers.get(event) ?? []) {
        cb(...args);
      }
    },
  };
}

function attachFakeRoom(engine: CallEngine, fakeRoom: ReturnType<typeof createFakeRoom>): void {
  const internal = engine as unknown as {
    room: unknown;
    updateRoomListeners: (room: unknown, op: "on" | "off") => void;
  };
  internal.room = fakeRoom;
  internal.updateRoomListeners(fakeRoom, "on");
}

function detachFakeRoom(engine: CallEngine, fakeRoom: ReturnType<typeof createFakeRoom>): void {
  const internal = engine as unknown as {
    room: unknown;
    updateRoomListeners: (room: unknown, op: "on" | "off") => void;
  };
  internal.updateRoomListeners(fakeRoom, "off");
  internal.room = null;
}

afterEach(() => {
  clearCallState();
  resetCallControls(true, false);
});

describe("engine LiveKit track mute promotion", () => {
  test("promotes local microphone TrackMuted and TrackUnmuted events into CallEngineEvents", () => {
    const engine = new CallEngine();
    const fakeRoom = createFakeRoom();
    attachFakeRoom(engine, fakeRoom);

    const observed: boolean[] = [];
    engine.on("localMicMuteChanged", (muted) => observed.push(muted));

    fakeRoom.emit(
      RoomEvent.TrackMuted,
      { source: Track.Source.Microphone, trackSid: "tr-local-mic", isMuted: true },
      { identity: "bob@example.com/web", isLocal: true },
    );
    fakeRoom.emit(
      RoomEvent.TrackUnmuted,
      { source: Track.Source.Microphone, trackSid: "tr-local-mic", isMuted: false },
      { identity: "bob@example.com/web", isLocal: true },
    );

    detachFakeRoom(engine, fakeRoom);
    expect(observed).toEqual([true, false]);
  });

  test("promotes remote microphone TrackMuted and TrackUnmuted events into CallEngineEvents", () => {
    const engine = new CallEngine();
    const fakeRoom = createFakeRoom();
    attachFakeRoom(engine, fakeRoom);

    const observed: Array<{ publicationSid: string; muted: boolean }> = [];
    engine.on("remoteTrackMuteChanged", (info) =>
      observed.push({
        publicationSid: info.publicationSid,
        muted: info.muted,
      }),
    );

    fakeRoom.emit(
      RoomEvent.TrackMuted,
      { source: Track.Source.Microphone, trackSid: "tr-remote-mic", isMuted: true },
      { identity: "carol@example.com/phone", isLocal: false },
    );
    fakeRoom.emit(
      RoomEvent.TrackUnmuted,
      { source: Track.Source.Microphone, trackSid: "tr-remote-mic", isMuted: false },
      { identity: "carol@example.com/phone", isLocal: false },
    );

    detachFakeRoom(engine, fakeRoom);
    expect(observed).toEqual([
      { publicationSid: "tr-remote-mic", muted: true },
      { publicationSid: "tr-remote-mic", muted: false },
    ]);
  });

  test("server mute flips local mic control to muted, and pressing toggleMic unmutes normally", async () => {
    const { engine, remoteTracks } = useCallEngine();
    const fakeRoom = createFakeRoom();
    attachFakeRoom(engine, fakeRoom);

    resetCallControls(true, false);
    expect($callMicEnabled.get()).toBe(true);

    // Simulate SFU MutePublishedTrack arriving on local mic publication
    fakeRoom.emit(
      RoomEvent.TrackMuted,
      { source: Track.Source.Microphone, trackSid: "tr-local-mic", isMuted: true },
      { identity: "bob@example.com/web", isLocal: true },
    );
    expect($callMicEnabled.get()).toBe(false);

    // User presses their normal mic button to unmute
    await toggleMic();
    expect($callMicEnabled.get()).toBe(true);
    expect(fakeRoom.setMicrophoneCalls).toEqual([true]);

    // Simulate remote track subscribed then muted by SFU
    fakeRoom.emit(
      RoomEvent.TrackSubscribed,
      { kind: Track.Kind.Audio },
      { source: Track.Source.Microphone, trackSid: "tr-carol-mic", isMuted: false },
      { identity: "carol@example.com/phone" },
    );
    expect(remoteTracks.value.find((t) => t.publicationSid === "tr-carol-mic")?.muted).toBe(false);

    fakeRoom.emit(
      RoomEvent.TrackMuted,
      { source: Track.Source.Microphone, trackSid: "tr-carol-mic", isMuted: true },
      { identity: "carol@example.com/phone", isLocal: false },
    );
    expect(remoteTracks.value.find((t) => t.publicationSid === "tr-carol-mic")?.muted).toBe(true);

    // Clean up remote tracks and room
    fakeRoom.emit(
      RoomEvent.TrackUnsubscribed,
      { kind: Track.Kind.Audio },
      { source: Track.Source.Microphone, trackSid: "tr-carol-mic", isMuted: true },
      { identity: "carol@example.com/phone" },
    );
    detachFakeRoom(engine, fakeRoom);
  });

  test("fast mute-then-unmute does not flicker when the superseded mute emits TrackMuted", async () => {
    const { engine } = useCallEngine();
    const fakeRoom = createFakeRoom();
    let releaseFirstMute!: () => void;
    let callCount = 0;
    fakeRoom.localParticipant.setMicrophoneEnabled = async (enabled: boolean) => {
      callCount += 1;
      fakeRoom.setMicrophoneCalls.push(enabled);
      if (callCount === 1) {
        await new Promise<void>((resolve) => {
          releaseFirstMute = resolve;
        });
        // LiveKit emits TrackMuted for the first (now-superseded) mute op.
        fakeRoom.emit(
          RoomEvent.TrackMuted,
          { source: Track.Source.Microphone, trackSid: "tr-local-mic", isMuted: true },
          { identity: "bob@example.com/web", isLocal: true },
        );
      } else {
        fakeRoom.emit(
          RoomEvent.TrackUnmuted,
          { source: Track.Source.Microphone, trackSid: "tr-local-mic", isMuted: false },
          { identity: "bob@example.com/web", isLocal: true },
        );
      }
    };
    attachFakeRoom(engine, fakeRoom);

    try {
      resetCallControls(true, false);
      const states: boolean[] = [];
      const unsubscribe = $callMicEnabled.listen((val) => states.push(val));

      // Fast mute enters LiveKit, then user immediately clicks unmute while mute is in flight.
      const muteOp = toggleMic();
      await Promise.resolve();
      const unmuteOp = toggleMic();
      expect($callMicEnabled.get()).toBe(true);

      // Let the first mute op finish and emit TrackMuted.
      releaseFirstMute();
      await Promise.all([muteOp, unmuteOp]);
      unsubscribe();

      // Only the initial optimistic false -> true; never flickered back to false.
      expect(states).toEqual([false, true]);
      expect($callMicEnabled.get()).toBe(true);
      expect(fakeRoom.setMicrophoneCalls).toEqual([false, true]);
    } finally {
      detachFakeRoom(engine, fakeRoom);
    }
  });
});

describe("roster and tiles mute-state promotion with presence fallback", () => {
  test("reflects LiveKit muted remote mic track in roster even without MUC presence mute", () => {
    const tracks: RemoteMediaTrack[] = [
      {
        participantIdentity: "carol@example.com/phone",
        publicationSid: "tr-carol-mic",
        kind: "audio",
        source: "microphone",
        track: fakeTrack,
        muted: true,
      },
      {
        participantIdentity: "dave@example.com/web",
        publicationSid: "tr-dave-mic",
        kind: "audio",
        source: "microphone",
        track: fakeTrack,
        muted: false,
      },
    ];

    const rows = buildCallRoster({
      remoteParticipantIdentities: ["carol@example.com/phone", "dave@example.com/web"],
      remoteTracks: tracks,
      localIdentity: "bob@example.com/web",
      localMicEnabled: false,
      localCameraEnabled: false,
      activeSpeakerIdentities: new Set<string>(),
      volumeRows: [],
      mutedKeys: new Set<string>(),
    });

    const micByLabel = Object.fromEntries(rows.map((r) => [r.label, r.micOn]));
    expect(micByLabel).toEqual({ You: false, carol: false, dave: true });
  });

  test("keeps MUC presence mutedKeys as fallback when remote track is not marked muted", () => {
    const tracks: RemoteMediaTrack[] = [
      {
        participantIdentity: "dave@example.com/web",
        publicationSid: "tr-dave-mic",
        kind: "audio",
        source: "microphone",
        track: fakeTrack,
        muted: false,
      },
    ];

    const rows = buildCallRoster({
      remoteParticipantIdentities: ["dave@example.com/web"],
      remoteTracks: tracks,
      localIdentity: "bob@example.com/web",
      localMicEnabled: true,
      localCameraEnabled: false,
      activeSpeakerIdentities: new Set<string>(),
      volumeRows: [],
      mutedKeys: new Set<string>(["dave@example.com/web"]),
    });

    const dave = rows.find((r) => r.label === "dave");
    expect(dave?.micOn).toBe(false);
  });

  test("reflects LiveKit muted remote mic track on call tiles", () => {
    const tracks: RemoteMediaTrack[] = [
      {
        participantIdentity: "carol@example.com/phone",
        publicationSid: "tr-carol-mic",
        kind: "audio",
        source: "microphone",
        track: fakeTrack,
        muted: true,
      },
    ];

    const tiles = buildCallTiles({
      remoteTracks: tracks,
      localTracks: [],
      localIdentity: "bob@example.com/web",
      micEnabled: true,
      mutedKeys: new Set<string>(),
    });

    const carolTile = tiles.find((t) => !t.isSelf && t.identity === "carol@example.com/phone");
    expect(carolTile?.micEnabledHint).toBe(false);
  });
});

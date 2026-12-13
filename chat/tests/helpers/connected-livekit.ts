// Fixtures injecting an already-connected room or transport events skip
// CallEngine.connect. Initialise the real SDK before fabricating that state.
import { loadLiveKit } from "../../src/lib/calls/livekit";

await loadLiveKit();
export {
  BackupCodecPolicy, ConnectionQuality, ConnectionState, DisconnectReason,
  RoomEvent, Track, type Room,
} from "livekit-client";

import { loadAppChunk } from "@/lib/app-chunk";

type LiveKit = typeof import("livekit-client");
let sdk: LiveKit | undefined;

/** Only connect loads the SDK. A rejected import remains retryable. */
export async function loadLiveKit(): Promise<void> {
  sdk ??= await loadAppChunk("calls", () => import("livekit-client"));
}

/** Room events and controls need the SDK synchronously once a room exists. */
export function liveKit(): LiveKit {
  if (!sdk) throw new Error("LiveKit is not loaded");
  return sdk;
}

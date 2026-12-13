import { shallowRef } from "vue";
import { reportChunkFailure } from "./telemetry";

export type AppChunk = "wasm" | "emoji" | "calls";

// The sign-in screen can need the WASM chunk before a chat controller exists.
export const failedChunks = shallowRef<ReadonlySet<AppChunk>>(new Set());

/** Wrap only the asset load. Connection, permission and search errors belong to the caller. */
export async function loadAppChunk<T>(chunk: AppChunk, load: () => Promise<T>): Promise<T> {
  try {
    const result = await load();
    if (failedChunks.value.has(chunk)) {
      const remaining = new Set(failedChunks.value);
      remaining.delete(chunk);
      failedChunks.value = remaining;
    }
    return result;
  } catch (error) {
    // A repeated failure should offer recovery again after dismissal.
    failedChunks.value = new Set(failedChunks.value).add(chunk);
    reportChunkFailure(chunk);
    throw error;
  }
}

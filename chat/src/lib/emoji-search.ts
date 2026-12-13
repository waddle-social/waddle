import { ref, shallowRef } from "vue";
import { loadAppChunk } from "@/lib/app-chunk";

// Both pickers and inline completion share the index. Only the search
// function arrives asynchronously, so each consumer uses its current query.
export const emojiSearch = shallowRef<typeof import("./emoji").searchEmoji>();
export const emojiSearchLoading = ref(false);

export async function loadEmojiSearch() {
  if (emojiSearch.value || emojiSearchLoading.value) return;
  emojiSearchLoading.value = true;
  try {
    const { searchEmoji } = await loadAppChunk("emoji", () => import("./emoji"));
    emojiSearch.value = searchEmoji;
  } catch {
    // The chunk loader offers recovery. Common and recent emoji still work.
  } finally {
    emojiSearchLoading.value = false;
  }
}

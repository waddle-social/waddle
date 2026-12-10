import { ref, watch, type ComputedRef, type Ref } from "vue";
import type { ScrollDirectionMode } from "@/lib/scroll-direction";

/**
 * Tracks whether a message scroll container has been scrolled away from
 * its "live edge" (the position where the newest message sits, which
 * depends on the user's scroll-direction preference):
 *
 *   - "social" / top-pinned mode → live edge is the TOP of the container.
 *     The user is away when scrollTop drifts past the threshold.
 *   - "chat" / bottom-pinned mode → live edge is the BOTTOM.
 *     The user is away when (scrollHeight − scrollTop − clientHeight)
 *     exceeds the threshold.
 *
 * When that happens the host component is expected to render a floating
 * "jump to latest" button. Click invokes `jump()` which delegates back
 * to the virtual-timeline-provided `scrollToEdge` callback.
 *
 * The composable doesn't own the scroll listener — the host wires its
 * existing `@scroll` handler to also call `updateDistance`. This keeps
 * the single-scroll-pass invariant the timeline already relies on.
 */
interface JumpToLiveEdgeHandle {
  /** Reactive: true when the user is "far enough" from the live edge. */
  shouldShow: Ref<boolean>;
  /** Messages that arrived while the user was away from the live edge. */
  newCount: Ref<number>;
  /** Call from the scroll handler to recompute on each scroll tick. */
  updateDistance: () => void;
  /** Click handler — scrolls back to the live edge. */
  jump: () => Promise<void>;
}

interface UseJumpToLiveEdgeInput {
  /** The scrolling element (the same one tracked by VirtualTimeline). */
  scrollElement: Ref<HTMLElement | null> | ComputedRef<HTMLElement | null>;
  /** Reactive scroll direction so the live-edge anchor flips when the
   * user toggles their preference mid-conversation. */
  mode: Ref<ScrollDirectionMode> | ComputedRef<ScrollDirectionMode>;
  /** Imperative scroll-to-edge handler — called by `jump()`. */
  scrollToEdge: (mode: ScrollDirectionMode) => Promise<boolean> | boolean;
  /** Pixels of drift from the live edge before the button appears.
   * Defaults to ~1 screen so casual scrolling for context doesn't
   * surface the button on every wheel tick. */
  threshold?: number;
  /** Row keys oldest to newest; rows added after the newest one seen at
   * the live edge count as new. Omit to show no count. */
  rowKeys?: () => readonly string[];
}

export function useJumpToLiveEdge(input: UseJumpToLiveEdgeInput): JumpToLiveEdgeHandle {
  const threshold = input.threshold ?? 320;
  const shouldShow = ref(false);
  const newCount = ref(0);
  let newestSeen: string | undefined;

  if (input.rowKeys) {
    watch(input.rowKeys, (keys) => {
      const seenAt = newestSeen === undefined ? -1 : keys.lastIndexOf(newestSeen);
      // Older history loading in leaves the newest row where it was.
      if (shouldShow.value && seenAt >= 0) newCount.value += keys.length - 1 - seenAt;
      newestSeen = keys[keys.length - 1];
    }, { immediate: true });
  }

  function setAway(away: boolean) {
    shouldShow.value = away;
    if (!away) newCount.value = 0;
  }

  function updateDistance() {
    const el = input.scrollElement.value;
    if (!el) {
      setAway(false);
      return;
    }
    if (input.mode.value === "social") {
      setAway(el.scrollTop > threshold);
    } else {
      const bottomGap = el.scrollHeight - el.scrollTop - el.clientHeight;
      setAway(bottomGap > threshold);
    }
  }

  async function jump() {
    const result = input.scrollToEdge(input.mode.value);
    if (result instanceof Promise) await result;
    setAway(false);
  }

  return { shouldShow, newCount, updateDistance, jump };
}

import { computed, shallowReactive } from "vue";

// One budget for interactive history across rooms, DMs, threads and inbox
// previews. Once an XEP-0313 query is sent, keep its slot until the IQ
// finishes. Only work still waiting for a slot can be cancelled.
const waiting = new Set<() => void>();
let running = 0;

export function scheduleArchive<T>(query: () => Promise<T>, signal?: AbortSignal): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    function cancel() {
      waiting.delete(start);
      reject(signal?.reason);
    }
    function start() {
      waiting.delete(start);
      signal?.removeEventListener("abort", cancel);
      running++;
      void execute();
    }
    async function execute() {
      try {
        resolve(await query());
      } catch (error) {
        reject(error);
      } finally {
        running--;
        waiting.values().next().value?.();
      }
    }
    if (signal?.aborted) cancel();
    else if (running < 3) start();
    else {
      waiting.add(start);
      signal?.addEventListener("abort", cancel, { once: true });
    }
  });
}

export function createThreadRequests() {
  const requests = shallowReactive(new Map<string, AbortController>());
  const loadingOlderThreadIds = computed(() => new Set(requests.keys()));

  function cancelHiddenThreads(visible: readonly string[]) {
    for (const [id, request] of requests) {
      if (visible.includes(id)) continue;
      request.abort();
      requests.delete(id);
    }
  }

  function beginThread(threadId: string) {
    const controller = new AbortController();
    requests.set(threadId, controller);
    const { signal } = controller;
    return {
      signal,
      query: <T>(run: () => Promise<T>) => scheduleArchive(run, signal),
      finish() {
        // The panel may have closed and reopened while its IQ was in flight.
        if (requests.get(threadId) === controller) requests.delete(threadId);
      },
    };
  }

  return { loadingOlderThreadIds, cancelHiddenThreads, beginThread };
}

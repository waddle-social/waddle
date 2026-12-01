/**
 * Front door of federated display-name lookups.
 *
 * Any label for a remote person with no known name asks for one here (the
 * display-name directory calls {@link RemoteNameResolver.request} on a
 * miss). The WASM client owns the real policy (own domain, rooms,
 * in-flight de-duplication, negative caching, concurrency and per-minute
 * budgets); this layer only keeps rendering cheap and bounded:
 *
 * - a request is a synchronous set insert, safe to make while rendering;
 * - a JID is asked about at most once per `retryAfterMs` here, whatever the
 *   label re-reads;
 * - at most `maxOutstanding` calls wait on the client at once, the rest queue
 *   (bounded) so a room full of remote members cannot flood it.
 */
import { bareJidKey } from "@/lib/xmpp/jid";

export interface RemoteNameResolverDeps {
  /** The client's `resolve_display_name`: the name, or `null`. */
  resolve: (bareJid: string) => Promise<string | null | undefined>;
  /** Remember the learned name. */
  record: (bareJid: string, name: string) => void;
  /** Whether `bareJid` is worth asking about (a remote person). */
  isCandidate: (bareJid: string) => boolean;
  now?: () => number;
}

export interface RemoteNameResolverOptions {
  maxOutstanding?: number;
  maxQueued?: number;
  retryAfterMs?: number;
}

export class RemoteNameResolver {
  private readonly queue: string[] = [];
  private readonly queued = new Set<string>();
  private readonly attempted = new Map<string, number>();
  private outstanding = 0;
  private scheduled = false;
  private disposed = false;
  private readonly maxOutstanding: number;
  private readonly maxQueued: number;
  private readonly retryAfterMs: number;

  constructor(
    private readonly deps: RemoteNameResolverDeps,
    options: RemoteNameResolverOptions = {},
  ) {
    this.maxOutstanding = options.maxOutstanding ?? 8;
    this.maxQueued = options.maxQueued ?? 256;
    this.retryAfterMs = options.retryAfterMs ?? 60_000;
  }

  /** Ask for the name of `jid` (a real bare or full JID). Never throws. */
  request(jid: string | null | undefined): void {
    if (this.disposed || !jid?.includes("@")) return;
    const key = bareJidKey(jid);
    if (this.queued.has(key) || this.queue.length >= this.maxQueued) return;
    const last = this.attempted.get(key);
    const now = (this.deps.now ?? Date.now)();
    if (last !== undefined && now - last < this.retryAfterMs) return;
    if (!this.deps.isCandidate(key)) return;
    this.queued.add(key);
    this.queue.push(key);
    this.schedule();
  }

  /** Stop: queued and late results are dropped. */
  dispose(): void {
    this.disposed = true;
    this.queue.length = 0;
    this.queued.clear();
    this.attempted.clear();
  }

  private schedule(): void {
    if (this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      this.pump();
    });
  }

  private pump(): void {
    while (!this.disposed && this.outstanding < this.maxOutstanding) {
      const key = this.queue.shift();
      if (key === undefined) return;
      this.attempted.set(key, (this.deps.now ?? Date.now)());
      this.outstanding += 1;
      void this.run(key);
    }
  }

  private async run(key: string): Promise<void> {
    try {
      const name = await this.deps.resolve(key);
      if (!this.disposed && name) this.deps.record(key, name);
    } catch {
      // A failed lookup only leaves the label as it was.
    } finally {
      this.queued.delete(key);
      this.outstanding -= 1;
      if (this.queue.length > 0) this.schedule();
    }
  }
}

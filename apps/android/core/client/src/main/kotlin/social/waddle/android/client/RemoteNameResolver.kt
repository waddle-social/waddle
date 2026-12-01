package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import social.waddle.android.client.store.DisplayNameStore

/** Outcome of one remote profile read. */
sealed interface RemoteNameLookup {
    /** A name (vCard FN, else nickname) was found and recorded. */
    data object Found : RemoteNameLookup

    /** The profile answered but carries no name. */
    data object NoName : RemoteNameLookup

    /** The remote server answered with a stanza error (forbidden, service-unavailable, ...). */
    data object StanzaError : RemoteNameLookup

    /** Transport failure or superseded; retried after the short TTL. */
    data object Failed : RemoteNameLookup

    /** No live session right now (disconnected, mid-relogin); retried within seconds. */
    data object NotReady : RemoteNameLookup
}

internal fun interface RemoteNameFetcher {
    suspend fun fetch(jid: String): RemoteNameLookup
}

/**
 * When a remote person has no learned display name, read their vCard4
 * (XEP-0292, served over S2S) and record the name. Policy:
 *
 * - never for the own domain, rooms, anonymous occupants or a JID whose
 *   name is already known;
 * - one in-flight lookup per JID, at most [maxConcurrent] overall;
 * - negative cache: [RETRY_TTL_MILLIS] after a miss or transport failure,
 *   [ERROR_TTL_MILLIS] after a stanza error;
 * - at most [maxPerMinute] lookups put on the wire per rolling minute,
 *   counted when the lookup actually starts (after it holds a permit),
 *   not when it was requested; excess requests are dropped (not
 *   cached), so a later [ensure] retries;
 * - [watch]ed JIDs (on screen) are re-[ensure]d every
 *   [REVALIDATE_TICK_MILLIS], so a dropped or not-ready lookup is
 *   retried while the person is still shown; the ticker only runs
 *   while something is watched, and every retry still passes the TTLs
 *   and the per-minute budget;
 * - [clear] (login/logout) drops all state and cancels in-flight lookups.
 */
internal class RemoteNameResolver(
    private val names: DisplayNameStore,
    private val fetcher: RemoteNameFetcher,
    private val scope: CoroutineScope,
    private val ownJid: () -> String?,
    private val isRoom: (String) -> Boolean = { false },
    private val clock: () -> Long = System::currentTimeMillis,
    maxConcurrent: Int = MAX_CONCURRENT,
    private val maxPerMinute: Int = MAX_PER_MINUTE,
) : RemoteNameSource {
    private val lock = Any()
    private val permits = Semaphore(maxConcurrent)

    /** key → job, while a lookup is in flight. */
    private val inFlight = HashMap<String, Job>()

    /** key → earliest time a new lookup may start. */
    private val retryAt = HashMap<String, Long>()
    private val startedAt = ArrayDeque<Long>()
    private var epoch = 0L

    /** key → number of surfaces currently watching it. */
    private val watchers = HashMap<String, Int>()
    private var ticker: Job? = null

    override fun watch(jid: String?): () -> Unit {
        val key = remoteUserOf(jid, ownJid(), isRoom)?.bareJid ?: return {}
        synchronized(lock) {
            watchers[key] = (watchers[key] ?: 0) + 1
            if (ticker == null) ticker = scope.launch { retryWatched() }
        }
        ensure(key)
        var released = false
        return {
            synchronized(lock) {
                if (!released) {
                    released = true
                    val remaining = (watchers[key] ?: 0) - 1
                    if (remaining > 0) {
                        watchers[key] = remaining
                    } else {
                        watchers -= key
                        if (watchers.isEmpty()) {
                            ticker?.cancel()
                            ticker = null
                        }
                    }
                }
            }
        }
    }

    private suspend fun retryWatched() {
        while (true) {
            delay(REVALIDATE_TICK_MILLIS)
            val keys = synchronized(lock) { watchers.keys.toList() }
            keys.forEach(::ensure)
        }
    }

    override fun ensure(jid: String?) {
        val user = remoteUserOf(jid, ownJid(), isRoom) ?: return
        val key = user.bareJid
        if (names.names.value.nameOf(key) != null) return
        synchronized(lock) {
            if (key in inFlight) return
            val now = clock()
            if ((retryAt[key] ?: Long.MIN_VALUE) > now) return
            start(key, epoch)
        }
    }

    /** Sign-out/relogin: forget everything and cancel in-flight lookups. */
    fun clear() {
        synchronized(lock) {
            inFlight.values.forEach { it.cancel() }
            inFlight.clear()
            retryAt.clear()
            startedAt.clear()
            epoch++
        }
    }

    /** Caller holds [lock]. */
    private fun start(key: String, startEpoch: Long) {
        inFlight[key] = scope.launch {
            // null: the per-minute budget refused the start; nothing is cached.
            val outcome: RemoteNameLookup? = try {
                permits.withPermit {
                    // Budget the wire lookup itself: a job that waited for
                    // a permit is charged now, not when it was requested.
                    if (tryReserveStart(startEpoch)) fetcher.fetch(key) else null
                }
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: Throwable) {
                RemoteNameLookup.Failed
            }
            synchronized(lock) {
                if (epoch != startEpoch) return@launch
                inFlight -= key
                val ttl = when (outcome) {
                    RemoteNameLookup.Found, null -> null
                    RemoteNameLookup.NotReady -> NOT_READY_TTL_MILLIS
                    RemoteNameLookup.StanzaError -> ERROR_TTL_MILLIS
                    RemoteNameLookup.NoName, RemoteNameLookup.Failed -> RETRY_TTL_MILLIS
                }
                if (ttl != null) retryAt[key] = clock() + ttl
            }
        }
    }

    /** Whether this lookup may go on the wire now; records the start when it may. */
    private fun tryReserveStart(startEpoch: Long): Boolean = synchronized(lock) {
        if (epoch != startEpoch) return false
        val now = clock()
        while (startedAt.isNotEmpty() && now - startedAt.first() >= MINUTE_MILLIS) startedAt.removeFirst()
        if (startedAt.size >= maxPerMinute) return false
        startedAt.addLast(now)
        true
    }

    companion object {
        const val NOT_READY_TTL_MILLIS = 15L * 1000
        const val REVALIDATE_TICK_MILLIS = 30L * 1000
        const val MAX_CONCURRENT = 4
        const val MAX_PER_MINUTE = 30
        const val RETRY_TTL_MILLIS = 10L * 60 * 1000
        const val ERROR_TTL_MILLIS = 60L * 60 * 1000
        private const val MINUTE_MILLIS = 60L * 1000
    }
}

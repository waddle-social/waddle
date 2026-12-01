package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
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

    /** Transport failure, no session, or superseded; retried after the short TTL. */
    data object Failed : RemoteNameLookup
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
 * - at most [maxPerMinute] lookups started per rolling minute; excess
 *   requests are dropped (not cached), so a later render retries;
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

    override fun ensure(jid: String?) {
        val user = remoteUserOf(jid, ownJid(), isRoom) ?: return
        val key = user.bareJid
        if (names.names.value.nameOf(key) != null) return
        synchronized(lock) {
            if (key in inFlight) return
            val now = clock()
            if ((retryAt[key] ?: Long.MIN_VALUE) > now) return
            while (startedAt.isNotEmpty() && now - startedAt.first() >= MINUTE_MILLIS) startedAt.removeFirst()
            if (startedAt.size >= maxPerMinute) return
            startedAt.addLast(now)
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
            val outcome = try {
                permits.withPermit { fetcher.fetch(key) }
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: Throwable) {
                RemoteNameLookup.Failed
            }
            synchronized(lock) {
                if (epoch != startEpoch) return@launch
                inFlight -= key
                val ttl = when (outcome) {
                    RemoteNameLookup.Found -> null
                    RemoteNameLookup.StanzaError -> ERROR_TTL_MILLIS
                    RemoteNameLookup.NoName, RemoteNameLookup.Failed -> RETRY_TTL_MILLIS
                }
                if (ttl != null) retryAt[key] = clock() + ttl
            }
        }
    }

    companion object {
        const val MAX_CONCURRENT = 4
        const val MAX_PER_MINUTE = 30
        const val RETRY_TTL_MILLIS = 10L * 60 * 1000
        const val ERROR_TTL_MILLIS = 60L * 60 * 1000
        private const val MINUTE_MILLIS = 60L * 1000
    }
}

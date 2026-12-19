package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.ConversationKind
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleRoomMembership
import social.waddle.client.ffi.WaddleSetRoomMembershipOutcome
import social.waddle.client.ffi.WaddleStanzaErrorType
import java.util.concurrent.ConcurrentHashMap

/** Outcome of joining a room on another server ([RemoteRoomVerbs.join]). */
sealed interface RemoteRoomJoinResult {
    /** In the room, and its XEP-0402 bookmark (autojoin on) is saved. */
    data class Joined(val roomJid: String) : RemoteRoomJoinResult

    /** In the room for now, but the bookmark that rejoins it was not saved. */
    data class JoinedNotSaved(val roomJid: String) : RemoteRoomJoinResult

    /** The room, or the way to it, refused or never answered. */
    data class Failed(val failure: RemoteRoomFailure) : RemoteRoomJoinResult

    /** No live session to carry the join. */
    data object NotConnected : RemoteRoomJoinResult
}

/** Whether a room let the account in ([RemoteRoomVerbs.enter]). */
sealed interface RoomEntryResult {
    data object Entered : RoomEntryResult

    /** The room, or the way to it, refused or never answered. */
    data class Refused(val failure: RemoteRoomFailure) : RoomEntryResult

    /** No live session to carry the join. */
    data object NotConnected : RoomEntryResult
}

/**
 * Why a join to a room failed (web `remote-outcome.ts` families), on this
 * account's server or another. The room's server, or the home server on
 * its behalf, answers the join presence with an RFC 6120 §8.3 error.
 */
enum class RemoteRoomFailure {
    /** `item-not-found` / `gone`: no such room, or one on another server that is not open to ours. */
    NOT_FOUND,

    /** XEP-0045 status 201: the join would have created the room; it was left at once. */
    ROOM_MISSING,

    /** `forbidden` and other refusals: the room's server does not let this account in. */
    FORBIDDEN,

    /** `registration-required`: members only. */
    MEMBERS_ONLY,

    /** `not-authorized`: a password or an invitation is needed. */
    NEEDS_PASSWORD,

    /** `conflict`: someone there already uses this nickname. */
    NICK_IN_USE,

    /** `remote-server-not-found` / `remote-server-timeout`: the server can't be reached. */
    UNREACHABLE,

    /** Nothing answered the join in time. */
    NO_ANSWER,

    /** `service-unavailable` and kin: the room can't take you now. */
    UNAVAILABLE,

    /** Any other answer. */
    OTHER,
}

/** What one presence from the room says about a join in flight. */
internal sealed interface JoinAnswer {
    data class Entered(val created: Boolean) : JoinAnswer

    data class Refused(val condition: String?, val type: WaddleStanzaErrorType?) : JoinAnswer
}

/**
 * The answer [presence] gives to our join of [room] (a canonical bare
 * JID): an error presence from the room refuses it, our own presence
 * (status 110) admits it; anything else (other occupants, history) is no
 * answer yet.
 */
internal fun joinAnswerOf(room: String, presence: WaddlePresence): JoinAnswer? {
    val from = presence.from ?: return null
    if (normalizedBareJid(from) != room) return null
    return when {
        presence.presenceType == ERROR_PRESENCE -> JoinAnswer.Refused(presence.errorCondition, presence.errorType)
        SELF_PRESENCE in presence.mucStatusCodes && presence.presenceType != UNAVAILABLE_PRESENCE ->
            JoinAnswer.Entered(created = ROOM_CREATED in presence.mucStatusCodes)
        else -> null
    }
}

/** The failure family of a refused join (condition first, then error type). */
fun remoteRoomFailureOf(condition: String?, type: WaddleStanzaErrorType? = null): RemoteRoomFailure =
    when (condition?.trim()?.lowercase()) {
        "item-not-found", "gone" -> RemoteRoomFailure.NOT_FOUND
        "registration-required" -> RemoteRoomFailure.MEMBERS_ONLY
        "not-authorized" -> RemoteRoomFailure.NEEDS_PASSWORD
        "conflict" -> RemoteRoomFailure.NICK_IN_USE
        "forbidden", "not-allowed", "policy-violation", "subscription-required" -> RemoteRoomFailure.FORBIDDEN
        "remote-server-not-found", "remote-server-timeout", "resource-constraint", "recipient-unavailable" ->
            RemoteRoomFailure.UNREACHABLE
        "service-unavailable", "feature-not-implemented" -> RemoteRoomFailure.UNAVAILABLE
        else -> when (type) {
            WaddleStanzaErrorType.WAIT -> RemoteRoomFailure.UNREACHABLE
            WaddleStanzaErrorType.AUTH -> RemoteRoomFailure.FORBIDDEN
            else -> RemoteRoomFailure.OTHER
        }
    }

/**
 * Joins that wait for the room's answer, so a refusal reaches the user.
 * The join itself is plain XEP-0045 through the shared join coordinator.
 *
 * [join] is for a room on another server (`urn:waddle:s2s:0`) the user
 * adds: it is saved as an XEP-0402 bookmark with autojoin on, so every
 * session of the account (and this one after a reconnect) rejoins it.
 * [enter] is for any room, on this account's server too, and saves nothing.
 */
internal class RemoteRoomVerbs(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
    private val sessionPrefs: SessionPrefs,
    private val events: Flow<XmppEvent>,
    private val ensureJoined: suspend (roomJid: String, nick: String) -> VerbResult,
    private val refreshTopology: suspend (ActiveSession.OwnerLease) -> Boolean,
    /** Outlives every screen: a join that was sent is seen through here. */
    private val scope: CoroutineScope,
    private val answerTimeoutMillis: Long = REMOTE_JOIN_ANSWER_MILLIS,
) {
    /** Whether the account's domain advertises `urn:waddle:s2s:0`; `false` offline. */
    suspend fun supportsRemoteRooms(): Boolean = activeSession.fetch { it.supportsRemoteRooms() } ?: false

    /** The name [domain] gives itself (its `server/im` disco#info identity); `null` offline or when it names none. */
    suspend fun serverName(domain: String): String? =
        activeSession.fetch { it.serverDisplayName(domain).orEmpty() }?.takeIf { it.isNotBlank() }

    /** Join [roomJid] (a canonical bare JID, see [parseRoomAddress]) as [nick] and keep it. */
    suspend fun join(roomJid: String, nick: String, password: String? = null): RemoteRoomJoinResult {
        val lease = activeSession.captureOwnerLease() ?: return RemoteRoomJoinResult.NotConnected
        val room = normalizedBareJid(roomJid)
        // Held before the join leaves: the join sends it, a refusal forgets it, a rejoin reuses it.
        if (password != null) stores.roomPasswordStore.remember(room, password)
        return when (val entry = attempt(lease, room, nick) { result, _ -> result is RoomEntryResult.Refused }) {
            RoomEntryResult.NotConnected -> RemoteRoomJoinResult.NotConnected
            is RoomEntryResult.Refused -> RemoteRoomJoinResult.Failed(entry.failure)
            RoomEntryResult.Entered -> {
                val saved = saveBookmark(lease, room)
                refreshTopology(lease)
                if (saved) RemoteRoomJoinResult.Joined(room) else RemoteRoomJoinResult.JoinedNotSaved(room)
            }
        }
    }

    /**
     * Join [roomJid] as [nick] and wait for the room's answer, saving no
     * bookmark: the caller opens a room only once it is let in. A room the
     * account was in before keeps its place in the joined set unless it is
     * gone, so a reconnect tries it again; any other is only kept once it
     * has let the account in. That holds for a caller that stops waiting
     * too: cancelling this drops the answer, not what follows from it.
     */
    suspend fun enter(roomJid: String, nick: String): RoomEntryResult =
        scope.async { enterToTheEnd(roomJid, nick) }.await()

    private suspend fun enterToTheEnd(roomJid: String, nick: String): RoomEntryResult {
        val lease = activeSession.captureOwnerLease() ?: return RoomEntryResult.NotConnected
        val room = normalizedBareJid(roomJid)
        val entry = attempt(lease, room, nick) { result, wasJoined ->
            // An unsent join is kept as the wish to be in the room; nobody is waiting for this one.
            !wasJoined || (result as? RoomEntryResult.Refused)?.failure == RemoteRoomFailure.ROOM_MISSING
        }
        // A members-only room is first listed once the account is let in.
        val isListed = stores.roomStore.topology.value.channels.any { normalizedBareJid(it.roomJid) == room }
        if (entry == RoomEntryResult.Entered && !isListed) refreshTopology(lease)
        return entry
    }

    /** One try at a room. Another can begin before this one has its answer. */
    private class Attempt(val lease: ActiveSession.OwnerLease, val wasJoined: Boolean) {
        @Volatile
        var isOver = false
    }

    /** The last try at each room; it alone decides what a failure leaves behind. */
    private val lastAttempts = ConcurrentHashMap<String, Attempt>()

    /**
     * Joins [room] and settles whether the account is in it: kept once it
     * is let in, however late, and dropped after a failure that [drops]
     * it, unless a newer try is still to say.
     */
    private suspend fun attempt(
        lease: ActiveSession.OwnerLease,
        room: String,
        nick: String,
        drops: (result: RoomEntryResult, wasJoined: Boolean) -> Boolean,
    ): RoomEntryResult {
        val attempt = checkNotNull(
            lastAttempts.compute(room) { _, last ->
                // A try still under way has marked the room joined itself.
                val underWay = last?.takeIf { !it.isOver && it.lease == lease }
                Attempt(lease, wasJoined = underWay?.wasJoined ?: isJoined(room))
            },
        )
        try {
            val result = answerFrom(lease, room, nick)
            when {
                result == RoomEntryResult.Entered -> keep(lease, room)
                lastAttempts[room] === attempt && drops(result, attempt.wasJoined) -> forget(lease, room)
            }
            return result
        } finally {
            attempt.isOver = true
        }
    }

    private fun isJoined(room: String): Boolean =
        stores.roomStore.joinedRooms.value.any { normalizedBareJid(it) == room }

    /** The room's answer to our join; at once when this stream is already in it. */
    private suspend fun answerFrom(
        lease: ActiveSession.OwnerLease,
        room: String,
        nick: String,
    ): RoomEntryResult {
        if (stores.occupantJidStore.ownNickIn(room) != null) return RoomEntryResult.Entered
        val answer = when (val awaited = awaitJoin(room, nick)) {
            JoinWait.NotSent -> return RoomEntryResult.NotConnected
            JoinWait.TimedOut -> return RoomEntryResult.Refused(RemoteRoomFailure.NO_ANSWER)
            is JoinWait.Answered -> awaited.answer
        }
        return when {
            answer is JoinAnswer.Refused -> RoomEntryResult.Refused(remoteRoomFailureOf(answer.condition, answer.type))
            answer is JoinAnswer.Entered && answer.created -> {
                // Our join made a new room there: leave it rather than
                // own a room nobody asked for (web parity).
                invokeQuietly(lease) { it.leaveRoom(room, nick) }
                RoomEntryResult.Refused(RemoteRoomFailure.ROOM_MISSING)
            }
            else -> RoomEntryResult.Entered
        }
    }

    private sealed interface JoinWait {
        data object NotSent : JoinWait

        data object TimedOut : JoinWait

        data class Answered(val answer: JoinAnswer) : JoinWait
    }

    private suspend fun awaitJoin(room: String, nick: String): JoinWait = coroutineScope {
        // Subscribed before the join leaves, so a fast answer is not missed.
        val answer = async(start = CoroutineStart.UNDISPATCHED) {
            events.filterIsInstance<XmppEvent.Presence>().mapNotNull { joinAnswerOf(room, it.presence) }.first()
        }
        if (ensureJoined(room, nick) != VerbResult.Ok) {
            answer.cancel()
            return@coroutineScope JoinWait.NotSent
        }
        withTimeoutOrNull(answerTimeoutMillis) { JoinWait.Answered(answer.await()) }
            ?: JoinWait.TimedOut.also { answer.cancel() }
    }

    /** An earlier try that gave up may have dropped the room before its answer came. */
    private suspend fun keep(lease: ActiveSession.OwnerLease, room: String) {
        activeSession.runIfCurrent(lease) {
            if (!isJoined(room)) stores.roomStore.markJoined(room)
            persistQuietly { sessionPrefs.setJoinedRooms(stores.roomStore.joinedRooms.value) }
        }
    }

    /** The join did not hold: drop the room from the joined set so nothing rejoins it. */
    private suspend fun forget(lease: ActiveSession.OwnerLease, room: String) {
        activeSession.runIfCurrent(lease) {
            stores.roomStore.markLeft(room)
            persistQuietly { sessionPrefs.setJoinedRooms(stores.roomStore.joinedRooms.value) }
        }
    }

    /** XEP-0402 bookmark, autojoin on, keeping the room's notification mode. */
    private suspend fun saveBookmark(lease: ActiveSession.OwnerLease, room: String): Boolean {
        val mode = stores.notifySettingsStore.modeFor(room, ConversationKind.PRIVATE_GROUP)
        val outcome = invokeQuietly(lease) { it.setRoomMembership(room, WaddleRoomMembership.Joined(mode), null) }
        if (outcome !is WaddleSetRoomMembershipOutcome.Ok) return false
        return activeSession.applyIfCurrent(lease) { stores.notifySettingsStore.applyRoomUpdate(outcome.item) }
    }

    private suspend fun <T> invokeQuietly(
        lease: ActiveSession.OwnerLease,
        op: suspend (WaddleClientInterface) -> T,
    ): T? = try {
        when (val result = activeSession.invokeIfCurrent(lease, op)) {
            ActiveSession.LeaseInvocation.Stale,
            ActiveSession.LeaseInvocation.NotConnected,
            -> null
            is ActiveSession.LeaseInvocation.Completed -> result.value
        }
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: Throwable) {
        null
    }
}

/** Long enough for a first server-to-server connection to be set up. */
internal const val REMOTE_JOIN_ANSWER_MILLIS = 30_000L

private const val ERROR_PRESENCE = "error"
private const val UNAVAILABLE_PRESENCE = "unavailable"

/** XEP-0045 status 110: this presence is about the recipient itself. */
private const val SELF_PRESENCE: UShort = 110u

/** XEP-0045 status 201: a new room was created. */
private const val ROOM_CREATED: UShort = 201u

package social.waddle.android.client.calls

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import social.waddle.android.client.session.ActiveSession
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleCallSessionTerminateOutcome
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleInCallPresenceFlags
import social.waddle.client.ffi.WaddleJingleReason

/** One XEP-0272 `<muji/>` presence publication at the typed signaling boundary. */
internal data class MujiPresenceUpdate(
    val roomJid: String,
    val nick: String,
    val active: Boolean,
    val preparing: Boolean,
    val video: Boolean,
    val flags: WaddleInCallPresenceFlags,
)

/** Factory for a connection pinned to one exact ready account attempt. */
internal interface CallSignaling {
    /**
     * Capture the active attempt before a logical call action changes the
     * slot. The returned object never selects a later replacement client.
     */
    fun captureActiveConnection(): CallConnection?
}

/**
 * Typed, attempt-pinned call transport. Every normal FFI operation goes
 * through `ActiveSession.invokeIfCurrent`; only logout receives the distinct
 * retired implementation below.
 */
/**
 * The logout-only authority for the retired transport.  It cannot begin or
 * advance signaling or publish arbitrary state: its verbs encode only the
 * fixed cleanup shapes needed to leave an existing DM/Muji call.
 */
internal interface LogoutCallTeardown {
    suspend fun retractForLogout(peerBareJid: String, sid: String): Boolean
    suspend fun rejectForLogout(peerFullJid: String, sid: String): Boolean
    suspend fun cancelAcceptingCallForLogout(peerFullJid: String, sid: String): Boolean
    suspend fun terminateCallForLogout(peerFullJid: String, sid: String): WaddleCallSessionTerminateOutcome
    suspend fun finishTerminatedCallForLogout(peerFullJid: String, sid: String): Boolean
    suspend fun leaveMujiForLogout(roomJid: String, nick: String): Boolean
    suspend fun terminateMujiForLogout(roomJid: String, sid: String): Boolean
}

/** The mixer's IQ ack is separate from the Jingle session-accept. */
internal sealed interface MujiInitiation {
    data object Acknowledged : MujiInitiation
    data object Failed : MujiInitiation
    data class Refused(val explanation: String) : MujiInitiation
}

internal interface CallConnection {
    val lease: ActiveSession.OwnerLease?

    suspend fun applyIfCurrent(action: () -> Unit): Boolean
    suspend fun propose(peerBareJid: String, sid: String, media: WaddleCallMedia): Boolean
    suspend fun ringing(peerFullJid: String, sid: String): Boolean

    /**
     * Whether [peerBareJid] is a roster contact that receives this account's
     * presence (subscription `from` or `both`). Any failure to read the
     * roster answers false: no automatic reply is sent on a guess.
     */
    suspend fun receivesOurPresence(peerBareJid: String): Boolean
    suspend fun proceed(peerFullJid: String, sid: String): Boolean
    suspend fun reject(peerFullJid: String, sid: String): Boolean
    suspend fun rejectTieBreak(peerFullJid: String, sid: String): Boolean
    suspend fun retract(peerBareJid: String, sid: String): Boolean
    suspend fun retractTieBreak(peerFullJid: String, sid: String): Boolean
    suspend fun finish(peerFullJid: String, sid: String): Boolean
    suspend fun finishWithReason(
        peerFullJid: String,
        sid: String,
        reason: WaddleJingleReason,
    ): Boolean
    suspend fun finishMigrated(peerFullJid: String, oldSid: String, newSid: String): Boolean
    suspend fun sessionInitiate(
        peerFullJid: String,
        initiatorFullJid: String,
        sid: String,
        media: WaddleCallMedia,
    ): Boolean
    suspend fun sessionAccept(
        peerFullJid: String,
        responderFullJid: String,
        sid: String,
        media: WaddleCallMedia,
    ): Boolean
    suspend fun sessionTerminate(peerFullJid: String, sid: String, reason: WaddleJingleReason?): Boolean

    /**
     * The room's group-call mixer, discovered from the room's own host
     * (cached for the session); `null` when it advertises none or the
     * lookup failed.
     */
    suspend fun roomCallService(roomJid: String): String?
    suspend fun mujiSessionInitiate(
        roomJid: String,
        mixerJid: String,
        initiatorFullJid: String,
        sid: String,
        video: Boolean,
    ): MujiInitiation

    /**
     * Terminate at the room's mixer, resolved again through the session's
     * discovery cache — the same answer the session started with, also for
     * a terminate owed from before a process death.
     */
    suspend fun mujiSessionTerminate(roomJid: String, sid: String): Boolean
    suspend fun updateMujiPresence(update: MujiPresenceUpdate): Boolean
    suspend fun sessionTerminateWithOutcome(
        peerFullJid: String,
        sid: String,
        reason: WaddleJingleReason?,
    ): WaddleCallSessionTerminateOutcome
    suspend fun fetchExternalServices(call: CallState.Active): CallRelayServices
}

/** Two wrappers name the same transport only when they carry the same owner generation. */
internal fun CallConnection?.isSameActiveAttempt(other: CallConnection?): Boolean =
    this?.lease != null && this.lease == other?.lease

/** Production [CallSignaling] factory; it deliberately exposes no unpinned verb. */
internal class ClientCallSignaling(private val activeSession: ActiveSession) : CallSignaling {
    override fun captureActiveConnection(): CallConnection? =
        activeSession.captureOwnerLease()?.let { ActiveCallConnection(activeSession, it) }

    companion object {
        /** Logout-only capability captured before ordinary outbound authority is revoked. */
        fun forRetiredConnection(connection: ActiveSession.RetiredCallConnection): LogoutCallTeardown =
            RetiredCallTeardown(connection)
    }
}

private class ActiveCallConnection(
    private val activeSession: ActiveSession,
    override val lease: ActiveSession.OwnerLease,
) : CallConnection {
    override suspend fun applyIfCurrent(action: () -> Unit): Boolean =
        activeSession.applyIfCurrent(lease, action)

    override suspend fun propose(peerBareJid: String, sid: String, media: WaddleCallMedia): Boolean =
        verb { it.sendCallPropose(peerBareJid, sid, media.audio, media.video) }
    override suspend fun ringing(peerFullJid: String, sid: String): Boolean =
        verb { it.sendCallRinging(peerFullJid, sid) }
    override suspend fun receivesOurPresence(peerBareJid: String): Boolean = invokeOr(false) { client ->
        client.fetchRosterContacts().any { it.jid == peerBareJid && it.receivesOurPresence }
    }
    override suspend fun proceed(peerFullJid: String, sid: String): Boolean =
        verb { it.sendCallProceed(peerFullJid, sid) }
    override suspend fun reject(peerFullJid: String, sid: String): Boolean =
        verb { it.sendCallReject(peerFullJid, sid) }
    override suspend fun rejectTieBreak(peerFullJid: String, sid: String): Boolean = verb {
        it.sendCallRejectTieBreak(peerFullJid, sid)
    }
    override suspend fun retract(peerBareJid: String, sid: String): Boolean =
        verb { it.sendCallRetract(peerBareJid, sid) }
    override suspend fun retractTieBreak(peerFullJid: String, sid: String): Boolean = verb {
        it.sendCallRetractTieBreak(peerFullJid, sid)
    }
    override suspend fun finish(peerFullJid: String, sid: String): Boolean =
        verb { it.sendCallFinish(peerFullJid, sid) }
    override suspend fun finishWithReason(peerFullJid: String, sid: String, reason: WaddleJingleReason): Boolean =
        verb { it.sendCallFinishWithReason(peerFullJid, sid, reason) }
    override suspend fun finishMigrated(peerFullJid: String, oldSid: String, newSid: String): Boolean =
        verb { it.sendCallFinishMigrated(peerFullJid, oldSid, newSid) }
    override suspend fun sessionInitiate(
        peerFullJid: String,
        initiatorFullJid: String,
        sid: String,
        media: WaddleCallMedia,
    ): Boolean =
        verb { it.sendCallSessionInitiate(peerFullJid, initiatorFullJid, sid, media.audio, media.video) }
    override suspend fun sessionAccept(
        peerFullJid: String,
        responderFullJid: String,
        sid: String,
        media: WaddleCallMedia,
    ): Boolean =
        verb { it.sendCallSessionAccept(peerFullJid, responderFullJid, sid, media.audio, media.video) }
    override suspend fun sessionTerminate(peerFullJid: String, sid: String, reason: WaddleJingleReason?): Boolean =
        verb { it.sendCallSessionTerminate(peerFullJid, sid, reason) }
    override suspend fun roomCallService(roomJid: String): String? = invokeOr(null) {
        it.roomCallService(roomJid)
    }
    override suspend fun mujiSessionInitiate(
        roomJid: String,
        mixerJid: String,
        initiatorFullJid: String,
        sid: String,
        video: Boolean,
    ): MujiInitiation = invokeOr<MujiInitiation>(MujiInitiation.Failed) {
        try {
            it.sendMujiSessionInitiate(roomJid, mixerJid, initiatorFullJid, sid, video)
            MujiInitiation.Acknowledged
        } catch (error: WaddleException.Stanza) {
            if (error.condition == "forbidden") refusedWith(error.text) else MujiInitiation.Failed
        } catch (error: WaddleException.KnockRequired) {
            // No screen to wait on yet: show why the call is closed to us.
            refusedWith(error.text)
        }
    }

    private fun refusedWith(text: String?): MujiInitiation =
        if (text.isNullOrBlank()) MujiInitiation.Failed else MujiInitiation.Refused(text)

    override suspend fun mujiSessionTerminate(roomJid: String, sid: String): Boolean =
        verb { client -> client.terminateAtRoomMixer(roomJid, sid) }
    override suspend fun updateMujiPresence(update: MujiPresenceUpdate): Boolean = verb {
        it.updateMujiPresence(
            update.roomJid,
            update.nick,
            update.active,
            update.preparing,
            update.video,
            update.flags,
        )
        true
    }

    override suspend fun sessionTerminateWithOutcome(
        peerFullJid: String, sid: String, reason: WaddleJingleReason?,
    ): WaddleCallSessionTerminateOutcome = invokeOr(WaddleCallSessionTerminateOutcome.ERROR) {
        it.sendCallSessionTerminateWithOutcome(peerFullJid, sid, reason)
    }

    override suspend fun fetchExternalServices(call: CallState.Active): CallRelayServices =
        invokeOr<CallRelayServices>(CallRelayServices.Available(emptyList())) { client ->
            val mixer = when (call.kind) {
                CallKind.DM -> client.accountServices().calls
                CallKind.MUC -> call.mixerJid ?: client.roomCallService(call.peer)
            } ?: return@invokeOr CallRelayServices.Available(emptyList())
            currentCoroutineContext().ensureActive()
            try {
                CallRelayServices.Available(client.fetchExternalServices(mixer))
            } catch (error: WaddleException.Stanza) {
                if (error.condition != "forbidden") throw error
                CallRelayServices.Refused(error.text)
            }
        }

    private suspend fun verb(op: suspend (WaddleClientInterface) -> Boolean): Boolean = invokeOr(false, op)

    private suspend fun <T> invokeOr(fallback: T, op: suspend (WaddleClientInterface) -> T): T = try {
        when (val result = activeSession.invokeIfCurrent(lease, op)) {
            ActiveSession.LeaseInvocation.Stale,
            ActiveSession.LeaseInvocation.NotConnected,
            -> fallback
            is ActiveSession.LeaseInvocation.Completed -> result.value
        }
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: Throwable) {
        fallback
    }
}

/** Explicitly distinct from [ActiveCallConnection]; only logout may construct it. */
private class RetiredCallTeardown(
    private val connection: ActiveSession.RetiredCallConnection,
) : LogoutCallTeardown {
    override suspend fun retractForLogout(peerBareJid: String, sid: String): Boolean = call {
        it.sendCallRetract(peerBareJid, sid)
    }
    override suspend fun rejectForLogout(peerFullJid: String, sid: String): Boolean = call {
        it.sendCallReject(peerFullJid, sid)
    }
    override suspend fun cancelAcceptingCallForLogout(peerFullJid: String, sid: String): Boolean =
        call { it.sendCallFinishWithReason(peerFullJid, sid, WaddleJingleReason.CANCEL) }
    override suspend fun terminateCallForLogout(peerFullJid: String, sid: String): WaddleCallSessionTerminateOutcome =
        invokeOr(WaddleCallSessionTerminateOutcome.ERROR) {
            it.sendCallSessionTerminateWithOutcome(peerFullJid, sid, WaddleJingleReason.SUCCESS)
        }
    override suspend fun finishTerminatedCallForLogout(peerFullJid: String, sid: String): Boolean =
        call { it.sendCallFinish(peerFullJid, sid) }
    override suspend fun leaveMujiForLogout(roomJid: String, nick: String): Boolean = call {
        it.updateMujiPresence(
            roomJid, nick, active = false, preparing = false, video = false,
            flags = WaddleInCallPresenceFlags(handRaised = false, muted = false),
        )
        true
    }
    override suspend fun terminateMujiForLogout(roomJid: String, sid: String): Boolean =
        call { client -> client.terminateAtRoomMixer(roomJid, sid) }
    private suspend fun call(op: suspend (WaddleClientInterface) -> Boolean): Boolean = invokeOr(false, op)
    private suspend fun <T> invokeOr(fallback: T, op: suspend (WaddleClientInterface) -> T): T = try {
        op(connection.client)
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: Throwable) {
        fallback
    }
}

/** XEP-0272 leave, mixer half, at the room's own mixer; `false` when the room has none. */
private suspend fun WaddleClientInterface.terminateAtRoomMixer(roomJid: String, sid: String): Boolean {
    val mixer = roomCallService(roomJid) ?: return false
    sendMujiSessionTerminate(roomJid, mixer, sid)
    return true
}

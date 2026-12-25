package social.waddle.android.client.calls

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import social.waddle.android.client.bareJid
import social.waddle.client.ffi.WaddleCallSessionTerminateOutcome
import social.waddle.client.ffi.WaddleJingleReason

/** Reported when a `<reject/>` did not leave this device. */
internal const val CALL_REJECT_FAILED = "call reject failed"

/**
 * Owns the call-slot transition and wire effects for local teardown.
 * Kept separate from [CallStore]'s event reducer so lifecycle fencing
 * cannot grow that already-dense reducer further.
 */
internal class CallTeardown(
    private val stateLock: Any,
    private val state: MutableStateFlow<CallState>,
    private val muc: MucCallEngine,
    private val signaling: CallSignaling,
    private val ownFullJid: () -> String?,
    private val callbacks: CallTeardownCallbacks,
) {
    /**
     * Claim the local slot before waiting for an in-flight transport verb.
     * This lets explicit hang-up win a concurrent remote effect's state race;
     * [sendClaimedHangUp] later validates the same connection before sending.
     */
    fun claimHangUp(reason: WaddleJingleReason): CallTeardownRequest? {
        val sender = signaling.captureActiveConnection() ?: return null
        return synchronized(stateLock) {
            val live = state.value.connectionOrNull
            if (sender.lease != null && !live.isSameActiveAttempt(sender)) return@synchronized null
            callbacks.cancelTimers()
            val claimed = state.value
            state.value = CallState.Idle
            CallTeardownRequest(claimed, sender, ownFullJid(), reason)
        }
    }

    /**
     * The stream died under a call that was still being set up: nothing is
     * left to carry its signalling, so it ends. A ring nobody answered has
     * none under way; it stays, to be answered on the next stream.
     */
    fun claimSetup(): CallTeardownRequest? {
        val sender = signaling.captureActiveConnection() ?: return null
        return synchronized(stateLock) {
            val claimed = state.value
            val isSetup = claimed is CallState.Outgoing || claimed is CallState.MucPending ||
                (claimed is CallState.Incoming && claimed.accepting)
            val sid = claimed.sidOrNull
            if (!isSetup || sid == null) return@synchronized null
            callbacks.cancelTimers()
            state.value = CallState.Ended(sid, CallEndReason.Error)
            CallTeardownRequest(claimed, sender, ownFullJid(), WaddleJingleReason.GONE)
        }
    }

    /** Send the bounded teardown only while the connection attempt remains current. */
    suspend fun sendClaimedHangUp(request: CallTeardownRequest) {
        if (!request.sender.applyIfCurrent {}) return
        sendCurrentTeardown(request)
    }

    private val _owesEnding = MutableStateFlow(false)

    /** Whether a peer still has to be told, on a stream to come, that its call is over. */
    val owesEnding: StateFlow<Boolean> = _owesEnding.asStateFlow()

    /**
     * The 1:1 teardowns no stream could carry, owed to the peer until one
     * can (web `$pendingDmCallTerminate`). A room call owes its mixer
     * instead, through [MucCallSessionCache]. Guarded by [stateLock].
     */
    private var owed: List<CallTeardownRequest> = emptyList()
        set(value) {
            field = value
            _owesEnding.value = value.isNotEmpty()
        }

    private fun owe(request: CallTeardownRequest, error: String) {
        synchronized(stateLock) { owed = owed + request }
        callbacks.reportError(error)
    }

    /**
     * A fresh stream is ready: tell the peers what the last one could not.
     * Each ending is owed until its send is over, so that [owesEnding] holds
     * this stream meanwhile. If the stream dies halfway, the next one tries
     * again. A terminate it repeats is for a session the server no longer
     * knows, which counts as ended.
     */
    suspend fun sendOwed() {
        for (request in synchronized(stateLock) { owed }) {
            // One that fails is owed anew by the send, behind this entry.
            sendClaimedHangUp(request)
            synchronized(stateLock) { owed = owed - request }
        }
    }

    /** The session is over; its debts go with it. */
    fun clear() {
        synchronized(stateLock) { owed = emptyList() }
    }

    /** Logout-only: the retired transport is intentionally not a [CallConnection]. */
    suspend fun hangUpWith(sender: LogoutCallTeardown, ownJid: String?) {
        var current: CallState? = null
        synchronized(stateLock) {
            callbacks.cancelTimers()
            current = state.value
            state.value = CallState.Idle
        }
        when (val claimed = current ?: return) {
            is CallState.Active -> if (claimed.kind == CallKind.MUC) {
                muc.teardownActiveForLogout(claimed, sender, ownJid)
            } else {
                terminateActiveForLogout(claimed, sender)
            }
            is CallState.MucPending -> muc.teardownPendingForLogout(claimed, sender)
            is CallState.Outgoing -> {
                if (!sender.retractForLogout(bareJid(claimed.to), claimed.sid)) {
                    callbacks.reportError("call retract failed")
                }
            }
            is CallState.Incoming -> if (claimed.accepting) {
                if (!sender.cancelAcceptingCallForLogout(claimed.from, claimed.sid)) {
                    callbacks.reportError("call finish failed")
                }
            } else if (!sender.rejectForLogout(claimed.from, claimed.sid)) {
                callbacks.reportError(CALL_REJECT_FAILED)
            }
            else -> Unit
        }
    }

    private suspend fun sendCurrentTeardown(request: CallTeardownRequest) {
        val sender = request.sender
        when (val claimed = request.claimed) {
            is CallState.Active -> if (claimed.kind == CallKind.MUC) {
                muc.teardownActiveWithCurrent(claimed, sender, request.ownJid)
            } else {
                terminateActive(claimed, request)
            }
            is CallState.MucPending -> muc.teardownPendingWithCurrent(claimed, sender)
            is CallState.Outgoing -> {
                if (!sender.retract(bareJid(claimed.to), claimed.sid)) owe(request, "call retract failed")
            }
            is CallState.Incoming -> sendDecline(claimed, request)
            else -> Unit
        }
    }

    /**
     * `<reject/>` for an unanswered ring; once our `<proceed/>` is out, the
     * abandon verb is `<finish/>` with `<cancel/>` (a late reject would
     * contradict the proceed). False when it is owed instead.
     */
    suspend fun sendDecline(declined: CallState.Incoming, request: CallTeardownRequest): Boolean {
        val answered = if (declined.accepting) {
            request.sender.finishWithReason(declined.from, declined.sid, WaddleJingleReason.CANCEL)
        } else {
            request.sender.reject(declined.from, declined.sid)
        }
        if (!answered) owe(request, if (declined.accepting) "call finish failed" else CALL_REJECT_FAILED)
        return answered
    }

    suspend fun hangUpActiveIf(
        reason: WaddleJingleReason,
        refusal: String? = null,
        matches: (CallState.Active) -> Boolean,
    ) {
        val connection = signaling.captureActiveConnection() ?: return
        var current: CallState.Active? = null
        if (!connection.applyIfCurrent {
                synchronized(stateLock) {
                    val active = state.value
                    if (active !is CallState.Active ||
                        !matches(active) ||
                        !active.connection.isSameActiveAttempt(connection)
                    ) {
                        return@applyIfCurrent
                    }
                    callbacks.cancelTimers()
                    current = active
                    callbacks.mediaClosed(active)
                    state.value = refusal?.let { CallState.Ended(active.sid, CallEndReason.Refused(it)) }
                        ?: CallState.Idle
                }
            }
        ) {
                return
            }
        val claimed = current ?: return
        sendCurrentTeardown(CallTeardownRequest(claimed, connection, ownFullJid(), reason))
    }

    fun dismiss() {
        synchronized(stateLock) {
            if (state.value !is CallState.Ended) return
            callbacks.cancelTimers()
            state.value = CallState.Idle
            callbacks.clearError()
        }
    }

    private suspend fun terminateActive(current: CallState.Active, request: CallTeardownRequest) {
        val sender = request.sender
        if (!request.isSessionOver) {
            val outcome = sender.sessionTerminateWithOutcome(current.peer, current.sid, request.reason)
            if (outcome == WaddleCallSessionTerminateOutcome.ERROR) {
                owe(request, "call session terminate failed")
                return
            }
        }
        if (!sender.finish(current.peer, current.sid)) {
            owe(request.copy(isSessionOver = true), "call finish failed")
        }
    }

    private suspend fun terminateActiveForLogout(current: CallState.Active, sender: LogoutCallTeardown) {
        val outcome = sender.terminateCallForLogout(current.peer, current.sid)
        if (outcome == WaddleCallSessionTerminateOutcome.ERROR) {
            callbacks.reportError("call session terminate failed")
            return
        }
        if (!sender.finishTerminatedCallForLogout(current.peer, current.sid)) {
            callbacks.reportError("call finish failed")
        }
    }
}

/** A local hang-up already claimed the slot; its wire teardown remains attempt-pinned. */
internal data class CallTeardownRequest(
    val claimed: CallState,
    val sender: CallConnection,
    val ownJid: String?,
    val reason: WaddleJingleReason,
    /** The server has ended the Jingle session: only the XEP-0353 finish is left to send. */
    val isSessionOver: Boolean = false,
)

internal data class CallTeardownCallbacks(
    val cancelTimers: () -> Unit,
    val reportError: (String) -> Unit,
    val clearError: () -> Unit,
    val mediaClosed: (CallState.Active) -> Unit,
)

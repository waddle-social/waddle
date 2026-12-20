package social.waddle.android.client.calls

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import social.waddle.android.client.bareJid
import social.waddle.client.ffi.WaddleCallSessionTerminateOutcome
import social.waddle.client.ffi.WaddleJingleReason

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
     * left to carry its signalling, so it ends. A ring nobody answered is
     * dropped without a word: a reject would also silence the account's
     * other devices, which may still answer it.
     */
    fun claimSetup(): CallTeardownRequest? {
        val sender = signaling.captureActiveConnection() ?: return null
        return synchronized(stateLock) {
            val claimed = state.value
            val sid = claimed.sidOrNull
            if (sid == null || claimed is CallState.Active || claimed is CallState.Ended) return@synchronized null
            callbacks.cancelTimers()
            state.value = CallState.Ended(sid, CallEndReason.Error)
            if (claimed is CallState.Incoming && !claimed.accepting) return@synchronized null
            CallTeardownRequest(claimed, sender, ownFullJid(), WaddleJingleReason.GONE)
        }
    }

    /** Send the bounded teardown only while the connection attempt remains current. */
    suspend fun sendClaimedHangUp(request: CallTeardownRequest) {
        if (!request.sender.applyIfCurrent {}) return
        sendCurrentTeardown(request)
    }

    /**
     * The last 1:1 teardown no stream could carry, owed to the peer until
     * one can (web `$pendingDmCallTerminate`). A room call owes its mixer
     * instead, through [MucCallSessionCache]. Guarded by [stateLock].
     */
    private var owed: CallTeardownRequest? = null

    private fun owe(request: CallTeardownRequest, error: String) {
        synchronized(stateLock) { owed = request }
        callbacks.reportError(error)
    }

    /** A fresh stream is ready: tell the peer what the last one could not. */
    suspend fun sendOwed() {
        val request = synchronized(stateLock) { owed.also { owed = null } } ?: return
        try {
            sendClaimedHangUp(request)
        } catch (cancellation: CancellationException) {
            // This stream died too, halfway: the next one tries again.
            synchronized(stateLock) { owed = owed ?: request }
            throw cancellation
        }
    }

    /** The session is over; its debts go with it. */
    fun clear() {
        synchronized(stateLock) { owed = null }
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
                callbacks.reportError("call reject failed")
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
            is CallState.Incoming -> if (claimed.accepting) {
                if (!sender.finishWithReason(claimed.from, claimed.sid, WaddleJingleReason.CANCEL)) {
                    owe(request, "call finish failed")
                }
            } else if (!sender.reject(claimed.from, claimed.sid)) {
                owe(request, "call reject failed")
            }
            else -> Unit
        }
    }

    suspend fun hangUpActiveIf(sid: String, reason: WaddleJingleReason) {
        val connection = signaling.captureActiveConnection() ?: return
        var current: CallState.Active? = null
        if (!connection.applyIfCurrent {
                synchronized(stateLock) {
                    val active = state.value
                    if (active !is CallState.Active ||
                        active.sid != sid ||
                        !active.connection.isSameActiveAttempt(connection)
                    ) {
                        return@applyIfCurrent
                    }
                    callbacks.cancelTimers()
                    current = active
                    callbacks.mediaClosed(active)
                    state.value = CallState.Idle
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
        val outcome = sender.sessionTerminateWithOutcome(current.peer, current.sid, request.reason)
        if (outcome == WaddleCallSessionTerminateOutcome.ERROR) {
            owe(request, "call session terminate failed")
            return
        }
        if (!sender.finish(current.peer, current.sid)) callbacks.reportError("call finish failed")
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
)

internal data class CallTeardownCallbacks(
    val cancelTimers: () -> Unit,
    val reportError: (String) -> Unit,
    val clearError: () -> Unit,
    val mediaClosed: (CallState.Active) -> Unit,
)

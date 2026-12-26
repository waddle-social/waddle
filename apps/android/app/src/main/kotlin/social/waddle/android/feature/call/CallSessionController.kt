package social.waddle.android.feature.call

import android.app.ForegroundServiceStartNotAllowedException
import android.content.Context
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import social.waddle.android.R
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallKind
import social.waddle.android.client.calls.CallRelayServices
import social.waddle.android.client.calls.CallState
import social.waddle.android.service.CallForegroundService
import social.waddle.client.ffi.WaddleJingleReason

/**
 * Application-scoped glue between the call slot and the platform:
 * raises/stops the in-call foreground service and drives the media
 * controller — connect (grant check + XEP-0215 ICE fetch + LiveKit
 * join) when the slot turns `Active`, disconnect when it leaves.
 * Lives on the app graph, NOT an activity ViewModel, so an in-call
 * media session survives activity destruction.
 */
class CallSessionController(
    private val context: Context,
    private val sessionManager: XmppSessionManager,
    val media: CallMediaController,
    private val scope: CoroutineScope,
    private val liveParticipants: MucCallLiveParticipantsStore = MucCallLiveParticipantsStore(),
) {
    /**
     * Who is speaking in the call this device is in, as normalised bare
     * JIDs (ourselves included), from LiveKit's active speakers. A
     * speaker lights at once and is released [SPEAKING_RELEASE_MILLIS]
     * after the SFU drops them, so rings and bars never flicker between
     * words. Empty outside a connected call: speaking is only known for
     * our own call. Any screen may read it (People, Home, Members) via
     * `LocalAppGraph.current.callSessionController.speakingJids`.
     */
    val speakingJids: StateFlow<Set<String>> = media.activeSpeakers
        .map(::speakingBareJidsOf)
        .releasingAfter(SPEAKING_RELEASE_MILLIS)
        .stateIn(scope, SharingStarted.WhileSubscribed(), emptySet())

    // Written by the state collector, read by the media-connection
    // collector — separate coroutines on a multithreaded dispatcher,
    // so publication needs @Volatile (same pattern as
    // LiveKitCallMediaController.room).
    @Volatile
    private var connectedSid: String? = null

    /** The MUC call the live-roster projection currently mirrors. */
    private data class LiveMucCall(val roomJid: String, val selfNick: String?, val sid: String)

    // Only ever touched from the single state-collector coroutine.
    private var liveMucCall: LiveMucCall? = null

    fun start() {
        scope.launch {
            // collectLatest: a hang-up racing a slow media connect
            // cancels the connect instead of queueing behind it (the
            // controller tears its half-open Room down on cancellation).
            sessionManager.callStore.state.collectLatest { state -> onCallState(state) }
        }
        scope.launch {
            // A media-plane death without an XMPP terminate (SFU closed
            // the room, network loss past LiveKit's reconnect budget)
            // must still end the call — nothing else observes the media
            // transport, so an Active slot would otherwise hold the FGS
            // and a dead Room forever.
            media.connection.collect { connection -> onMediaConnection(connection) }
        }
        scope.launch {
            // collectLatest: the stream coming back calls off the rest.
            sessionManager.connectionState
                .map { it == ConnectionState.Ready }
                .distinctUntilChanged()
                .collectLatest { ready -> if (!ready) judgeCallWithoutStream() }
        }
        scope.launch {
            consumeCaughtUpLeaveMarkers()
        }
    }

    private suspend fun onCallState(state: CallState) {
        markLiveRosterLeftIfNeeded(state)
        when (state) {
            is CallState.Outgoing -> startCallService()
            is CallState.Active -> {
                startCallService()
                if (connectedSid != state.sid) {
                    // Session migration (XEP-0353 tie-break-2) replaces
                    // the sid while a Room may still be connected — the
                    // old media session must die before the new join.
                    disconnectMediaIfConnected()
                    connectMedia(state)
                }
                // Tail call inside collectLatest: mirrors the SFU roster
                // for as long as the slot stays this Active call; the
                // next state emission cancels it.
                if (state.kind == CallKind.MUC) projectLiveRoster(state)
            }
            is CallState.Incoming -> {
                // Migration passes through Incoming while the OLD call's
                // Room is still connected; tear it down here so the
                // microphone never outlives its call slot.
                disconnectMediaIfConnected()
                // Accepting from the ring is a foreground interaction —
                // raise the FGS now so the mic capture that starts on
                // Active is never a background-started capture.
                if (state.accepting) startCallService()
            }
            // Group-call setup is signaling-only (XEP-0272 §Joining) —
            // media connects when the slot goes Active with the join —
            // but the FGS must come up NOW, like Outgoing: the setup
            // runs multi-second presence/Jingle waits that must survive
            // backgrounding, and the mic capture that starts on Active
            // must never be a background-started capture.
            is CallState.MucPending -> startCallService()
            CallState.Idle, is CallState.Ended -> {
                disconnectMediaIfConnected()
                // Grace before stopping the FGS: a migration takeover
                // publishes Ended(old) moments before the accepting
                // ring for the new sid, and Android 12+ forbids
                // re-raising a dropped FGS from the background —
                // collectLatest cancels this delay when a newer state
                // lands inside the grace.
                delay(CallForegroundService.STOP_GRACE_MILLIS)
                stopCallService()
            }
        }
    }

    /**
     * Mirror the SFU's remote-participant identities (plus our own
     * LiveKit identity — remote lists never include self) into the
     * app-scoped roster store for the room this call owns.
     */
    private suspend fun projectLiveRoster(state: CallState.Active): Unit = coroutineScope {
        liveMucCall = LiveMucCall(roomJid = state.peer, selfNick = state.selfNick, sid = state.sid)
        launch {
            val microphone = combine(media.connection, media.micEnabled) { connection, enabled ->
                enabled.takeIf { connection == CallMediaConnection.Connected }
            }.filterNotNull()
            sessionManager.callStore.muc.mirrorMicrophone(state.sid, microphone)
        }
        media.remoteParticipantIdentities.collect { remotes ->
            liveParticipants.setParticipants(state.peer, remotes + state.join.identity)
        }
    }

    /**
     * The slot left the MUC call the projection mirrored: stamp the
     * self-leaving marker BEFORE dropping the live snapshot so the
     * resolved count decreases monotonically instead of bouncing back
     * to the stale Muji view for one presence RTT (web
     * markRoomLeavingCall parity).
     */
    private fun markLiveRosterLeftIfNeeded(state: CallState) {
        val left = liveMucCall ?: return
        if (state is CallState.Active && state.sid == left.sid) return
        liveMucCall = null
        liveParticipants.markLeaving(left.roomJid, left.selfNick)
        liveParticipants.clearRoom(left.roomJid)
    }

    /**
     * Consume a room's leave marker once the server-authoritative Muji
     * view no longer lists the marked nick — from then on the marker
     * would only mask a genuine re-join.
     */
    private suspend fun consumeCaughtUpLeaveMarkers() {
        combine(
            sessionManager.callStore.mucCallPresence.participants,
            liveParticipants.leavingRooms,
            ::Pair,
        ).collect { (participantsByRoom, leavingByRoom) ->
            for ((room, nick) in leavingByRoom) {
                if (participantsByRoom[room]?.contains(nick) != true) {
                    liveParticipants.clearLeaving(room)
                }
            }
        }
    }

    /**
     * One rule with the web (call-transport-recovery.ts): media runs over
     * LiveKit, so losing the XMPP stream alone does not end a call. A call
     * still being set up ends at once, and one whose media is not connected
     * has nothing left to keep it: that is looked at every
     * [MEDIA_GRACE_MILLIS], for as long as there is no stream. The
     * connection loop never gives up, so [OUTAGE_LIMIT_MILLIS] stands in
     * for the web's last attempt: past it a hang-up by the peer has been
     * out of reach for too long to keep the microphone open.
     */
    private suspend fun judgeCallWithoutStream() {
        sessionManager.callStore.abandonSetup()
        for (waited in MEDIA_GRACE_MILLIS..OUTAGE_LIMIT_MILLIS step MEDIA_GRACE_MILLIS) {
            delay(MEDIA_GRACE_MILLIS)
            val isConnected = media.connection.value == CallMediaConnection.Connected
            if (!isConnected || waited == OUTAGE_LIMIT_MILLIS) endCallForOutage()
        }
    }

    private fun endCallForOutage() {
        val call = sessionManager.callStore.state.value as? CallState.Active ?: return
        // On the controller scope: the stream's return must not cancel it halfway.
        scope.launch { sessionManager.callStore.hangUpActiveIf(call.sid, WaddleJingleReason.GONE) }
    }

    private suspend fun onMediaConnection(connection: CallMediaConnection) {
        if (connection !is CallMediaConnection.Failed) return
        val sid = connectedSid ?: return
        val current = sessionManager.callStore.state.value
        if (current is CallState.Active && current.sid == sid) {
            // The media is the call, with or without an XMPP stream (the
            // web's engine ends it here too): an Active slot pins a
            // foreground service and mic capture, so a dead Room must
            // end it. XEP-0166 §7.4: connectivity problems →
            // <connectivity-error/>. Scoped to the sid this media
            // session belonged to — by the time we run, the slot may
            // already be a migration ring or a fresh call.
            sessionManager.callStore.hangUpActiveIf(sid, WaddleJingleReason.CONNECTIVITY_ERROR)
        }
    }

    private suspend fun disconnectMediaIfConnected() {
        if (connectedSid != null) {
            connectedSid = null
            media.disconnect()
        }
    }

    private suspend fun connectMedia(state: CallState.Active) {
        val store = sessionManager.callStore
        val relay = store.fetchExternalServices(state)
        currentCoroutineContext().ensureActive()
        if (store.state.value !== state) return
        val services = when (relay) {
            is CallRelayServices.Available -> relay.services
            is CallRelayServices.Refused -> {
                val explanation = relay.explanation?.takeIf { it.isNotBlank() }
                    ?: context.getString(R.string.call_join_forbidden)
                endFailedMediaCall(state, explanation)
                return
            }
        }

        connectedSid = state.sid
        try {
            media.connect(state.join, state.media, iceServerConfigsFrom(services))
        } catch (_: CallMediaException) {
            // A half-open Room must never survive its call slot.
            disconnectMediaIfConnected()
            endFailedMediaCall(state)
        }
    }

    private fun endFailedMediaCall(call: CallState.Active, refusal: String? = null) {
        // The session exists but its media never will: XEP-0166 §7.4 <gone/>,
        // as on the web, so the peer is not left on it. On the controller
        // scope, because changing the slot cancels the collectLatest block
        // this is called from and would cancel its own terminate with it.
        scope.launch { sessionManager.callStore.hangUpActiveIf(call, WaddleJingleReason.GONE, refusal) }
    }

    private fun startCallService() {
        try {
            context.startForegroundService(CallForegroundService.intent(context))
        } catch (_: ForegroundServiceStartNotAllowedException) {
            // Outgoing/accept flows run foregrounded (UI tap or
            // notification action); the background-reachable
            // migration-takeover transition is covered by the FGS stop
            // grace, which keeps the already-running service alive
            // instead of re-raising it. Residual throws are OEM policy
            // edge cases; the call still works, just without the
            // priority bump.
        }
    }

    private fun stopCallService() {
        context.stopService(CallForegroundService.intent(context))
    }

    private companion object {
        /** Web `CALL_MEDIA_CONNECT_GRACE_MS`. */
        const val MEDIA_GRACE_MILLIS = 60_000L

        /** The web's ten reconnect attempts, 2 s doubling to 60 s, add up to about this. */
        const val OUTAGE_LIMIT_MILLIS = 6 * 60_000L
    }
}

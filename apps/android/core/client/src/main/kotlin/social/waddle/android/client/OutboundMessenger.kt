package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import social.waddle.android.client.prefs.QueuedOutboundMessage
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleSendMessageOutcome

/**
 * Outbound message sends plus the persisted offline queue:
 * [sendOrEnqueue] is the single manager-level send, and
 * [drainOutboundQueue] replays the queue on `SessionReady`.
 */
internal class OutboundMessenger(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
    private val sessionPrefs: SessionPrefs,
    private val dispatchEvent: (XmppEvent) -> Unit,
    /** The live transport refused a send: the stream may be half-open. */
    private val onTransportError: () -> Unit = {},
) {
    private val outboundQueue = OutboundQueue(sessionPrefs)
    private val sendMutex = Mutex()

    // Only acknowledged sends need a second index; pending sends are durable.
    // Keep actual sends for the session: a recipient error can follow any ack.
    // Bind entries to the login generation so same-account relogin is isolated.
    private val acknowledged = mutableMapOf<String, Pair<ActiveSession.OwnerLease, QueuedOutboundMessage>>()

    suspend fun clearAcknowledged() = sendMutex.withLock { acknowledged.clear() }

    /**
     * One manager-level send. The typed semantic intent is persisted
     * before the FFI call, and one generated UUID is used as both
     * message `id` and XEP-0359 `origin-id`. A transport-accepted send
     * stays durable until its matching XEP-0198 acknowledgement.
     */
    suspend fun sendOrEnqueue(
        conversationJid: String,
        isGroupchat: Boolean,
        body: String,
        extras: MessageSendExtras? = null,
    ): SendResult = sendMutex.withLock {
        val clientStanzaId = newClientStanzaId()
        val lease = activeSession.captureOwnerLease()
            ?: return@withLock SendResult(WaddleSendMessageOutcome.Error)
        val owner = lease.ownerBareJid
        val queued = QueuedOutboundMessage(
            ownerBareJid = owner,
            conversationJid = conversationJid,
            isGroupchat = isGroupchat,
            body = body,
            clientStanzaId = clientStanzaId,
            enqueuedAtMillis = System.currentTimeMillis(),
            replyToId = extras?.replyToId,
            replyToAuthorJid = extras?.replyToAuthorJid,
            replyParentBody = extras?.replyParentBody,
            threadId = extras?.threadId,
            threadParent = extras?.threadParent,
            sharedFiles = extras?.sharedFiles.orEmpty(),
            mentions = extras?.mentions.orEmpty(),
            markup = extras?.markup.orEmpty(),
            sticker = extras?.sticker,
        )
        // The durable write is linearized with logout revocation. Holding the
        // narrow transport fence through this one DataStore update prevents a
        // stale attempt from committing after logout has cleared persistence
        // and before a same-account successor starts draining its queue.
        val persisted = enqueueForCurrentLease(lease, queued)
            ?: return@withLock SendResult(WaddleSendMessageOutcome.Error)
        if (persisted == OutboundQueue.EnqueueResult.FULL) {
            return@withLock SendResult(WaddleSendMessageOutcome.Error)
        }

        // A logout/relogin can race the DataStore suspend point. Remove only
        // the row this stale attempt created; never touch a later owner's
        // durable queue, and never invoke its transport.
        if (!activeSession.isCurrent(lease)) {
            outboundQueue.remove(owner, clientStanzaId)
            return@withLock SendResult(WaddleSendMessageOutcome.Error)
        }

        // sendMessage validates the lease immediately before transport
        // selection and explicitly reports a stale no-transport outcome.
        val attempt = sendMessage(lease, conversationJid, isGroupchat, body, clientStanzaId, extras)
        if (attempt is ActiveSession.LeaseSendResult.Stale) {
            outboundQueue.remove(owner, clientStanzaId)
            return@withLock SendResult(WaddleSendMessageOutcome.Error)
        }
        val outcome = (attempt as ActiveSession.LeaseSendResult.Attempted).outcome
        if (outcome == WaddleSendMessageOutcome.TransportError) onTransportError()
        when (outcome) {
            is WaddleSendMessageOutcome.Sent,
            WaddleSendMessageOutcome.NotConnected,
            WaddleSendMessageOutcome.TransportError,
            -> SendResult(outcome, queuedId = clientStanzaId)
            else -> {
                outboundQueue.remove(owner, clientStanzaId)
                reportDroppedQueuedMessage(queued, outcome::class.simpleName ?: DROP_REASON_UNKNOWN)
                SendResult(outcome)
            }
        }
    }

    private suspend fun enqueueForCurrentLease(
        lease: ActiveSession.OwnerLease,
        queued: QueuedOutboundMessage,
    ): OutboundQueue.EnqueueResult? = try {
        when (
            val result = activeSession.runIfCurrentResult(
                lease,
            ) {
                outboundQueue.enqueue(queued)
            }
        ) {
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

    /**
     * Replays the persisted outbound queue through the live attempt's
     * client once per retained row on every fresh `SessionReady`.
     * Transport acceptance is deliberately at-least-once until the
     * matching XEP-0198 acknowledgement removes the durable intent;
     * server-side effect deduplication is the following P1 concern.
     * [include] limits this pass to some rows (see [OutboundQueue.drain]).
     */
    suspend fun drainOutboundQueue(include: (QueuedOutboundMessage) -> Boolean = { true }) {
        sendMutex.withLock {
            val lease = activeSession.captureOwnerLease() ?: return@withLock
            val owner = lease.ownerBareJid
            // Keep OutboundQueue.drain's snapshot membership recheck and its
            // send callback under sendMutex. acknowledgeDelivery uses this
            // same mutex, making the exact durable removal and transport
            // selection one ordered decision.
            outboundQueue.drain(
                ownerBareJid = owner,
                send = { queued ->
                    if (!activeSession.isCurrent(lease)) {
                        outboundQueue.remove(owner, queued.clientStanzaId)
                        return@drain WaddleSendMessageOutcome.NotConnected
                    }
                    val attempt = sendMessage(
                        lease = lease,
                        conversationJid = queued.conversationJid,
                        isGroupchat = queued.isGroupchat,
                        body = queued.body,
                        stanzaId = queued.clientStanzaId,
                        extras = queued.sendExtras(),
                    )
                    if (attempt is ActiveSession.LeaseSendResult.Stale) {
                        outboundQueue.remove(owner, queued.clientStanzaId)
                        return@drain WaddleSendMessageOutcome.NotConnected
                    }
                    val outcome = (attempt as ActiveSession.LeaseSendResult.Attempted).outcome
                    if (!activeSession.isCurrent(lease)) {
                        outboundQueue.remove(owner, queued.clientStanzaId)
                        WaddleSendMessageOutcome.NotConnected
                    } else {
                        outcome
                    }
                },
                onDropped = { queued, outcome ->
                    reportDroppedQueuedMessage(queued, outcome::class.simpleName ?: DROP_REASON_UNKNOWN)
                },
                include = include,
            )
        }
    }

    /** Rooms the current account's queued groupchat sends wait on. */
    suspend fun pendingRooms(): Set<String> {
        val lease = activeSession.captureOwnerLease() ?: return emptySet()
        return outboundQueue.pendingRooms(lease.ownerBareJid)
    }

    /** Persisted delivery ownership moves to the server before UI dispatch. */
    suspend fun acknowledgeDelivery(clientStanzaId: String) {
        // The durable membership check in drainOutboundQueue and the FFI send
        // share this authority.  An acknowledgement that acquires it first
        // removes the exact intent before replay can select a client; one
        // that arrives after replay has acquired it observes the resulting
        // at-least-once send and removes the row afterwards.  Do not put a
        // DataStore transaction around transport I/O: sendMutex is the only
        // cross-suspension serialization point.
        sendMutex.withLock {
            val lease = activeSession.captureOwnerLease() ?: return@withLock
            activeSession.runIfCurrent(lease) {
                pendingDelivery(lease.ownerBareJid, clientStanzaId)?.let { message ->
                    acknowledged[clientStanzaId] = lease to message
                }
                outboundQueue.acknowledge(lease.ownerBareJid, clientStanzaId)
            }
        }
    }

    /** Validate and remove durable intent before exposing a terminal failure. */
    suspend fun rejectDelivery(rejection: XmppEvent.MessageRejected): Boolean = sendMutex.withLock {
        val lease = activeSession.captureOwnerLease() ?: return@withLock false
        var accepted = false
        activeSession.runIfCurrent(lease) {
            val message = pendingDelivery(lease.ownerBareJid, rejection.stanzaId)
                ?: acknowledged[rejection.stanzaId]?.takeIf { it.first == lease }?.second
            if (message != null && rejection.matches(message)) {
                outboundQueue.remove(lease.ownerBareJid, rejection.stanzaId)
                stores.timelineStore.rejectOutbound(message.conversationJid, rejection.stanzaId, rejection.reason)
                acknowledged.remove(rejection.stanzaId)
                accepted = true
            }
        }
        accepted
    }

    private suspend fun pendingDelivery(owner: String, id: String): QueuedOutboundMessage? =
        sessionPrefs.outboundQueue.first().firstOrNull { it.ownerBareJid == owner && it.clientStanzaId == id }

    private suspend fun sendMessage(
        lease: ActiveSession.OwnerLease,
        conversationJid: String,
        isGroupchat: Boolean,
        body: String,
        stanzaId: String,
        extras: MessageSendExtras? = null,
    ): ActiveSession.LeaseSendResult {
        val mentionDirectory = if (isGroupchat) {
            stores.roomMentionDirectory(conversationJid)
        } else {
            stores.dmMentionDirectory(conversationJid)
        }
        val (finalBody, options) = preparedSend(stanzaId, body, extras, mentionDirectory)
        val attempt = activeSession.sendIfCurrent(lease) { client ->
            if (isGroupchat) {
                client.sendGroupchatMessage(conversationJid, finalBody, options)
            } else {
                client.sendChatMessage(conversationJid, finalBody, options)
            }
        }
        if (attempt is ActiveSession.LeaseSendResult.Stale) return attempt
        val outcome = (attempt as ActiveSession.LeaseSendResult.Attempted).outcome
        // A DM send has no reflection: insert the local echo so peer
        // mutations (reactions, markers) can resolve their target and
        // the sender can edit/retract the fresh message (see ownDmEcho).
        if (!isGroupchat && outcome is WaddleSendMessageOutcome.Sent) {
            val echo = ownDmEcho(
                ownJid = lease.ownerBareJid,
                peerJid = conversationJid,
                stanzaId = stanzaId,
                body = finalBody,
                options = options,
            )
            // sendIfCurrent releases the transport fence when the FFI call
            // returns. A logout or relogin can win before this local
            // projection, so publish the already-built echo only while its
            // exact owner lease remains current.
            activeSession.applyIfCurrent(lease) {
                stores.timelineStore.onLiveMessage(
                    echo,
                )
            }
        }
        return if (outcome is WaddleSendMessageOutcome.Sent) {
            ActiveSession.LeaseSendResult.Attempted(WaddleSendMessageOutcome.Sent(stanzaId))
        } else {
            ActiveSession.LeaseSendResult.Attempted(outcome)
        }
    }

    /**
     * A queued message will never be delivered (a permanent synchronous
     * rejection): `DeliveryFailed` flips any optimistic
     * row that tracks the id to the retryable failed state — factual,
     * not a faked ack — and the `Error` diagnostic surfaces the drop
     * even when no conversation screen is tracking it.
     */
    private fun reportDroppedQueuedMessage(message: QueuedOutboundMessage, reason: String) {
        dispatchEvent(XmppEvent.DeliveryFailed(message.clientStanzaId))
        dispatchEvent(XmppEvent.Error("dropped queued message to ${message.conversationJid}: $reason"))
    }

    private companion object {
        const val DROP_REASON_UNKNOWN = "rejected"
    }
}

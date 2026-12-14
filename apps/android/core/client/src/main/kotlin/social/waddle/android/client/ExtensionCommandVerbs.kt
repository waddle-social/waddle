package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleExtensionCommandResult

/**
 * `urn:waddle:extension:1` slash-command passthroughs (XEP-0050
 * ad-hoc commands on the extensions component). Same shape rules as
 * [StickerVerbs]: never throws past the seam — every call collapses
 * to a typed result.
 *
 * Discovery is cached once per session in
 * [SessionStores.extensionCommandStore] (the FFI walk is several IQ
 * round-trips); the post-wire store write is generation-gated
 * ([ProfileVerbs] precedent) so a slow discovery landing after a
 * relogin can never park a stale command set into the next session's
 * store. Failed or empty discoveries are not cached — the next call
 * retries.
 */
internal class ExtensionCommandVerbs(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
) {
    private val discoveryMutex = Mutex()

    /** Retry only the room's read-only discovery, never a moderator action.
     * Delays stay outside the session fence, so logout cannot be held up.
     */
    suspend fun roomCallCommands(roomJid: String): List<String> {
        val lease = activeSession.captureOwnerLease() ?: return emptyList()
        for (wait in listOf(0L, 500L, 1_000L)) {
            delay(wait)
            val nodes = queryRoomCommands(lease, roomJid) ?: continue
            return if (activeSession.isCurrent(lease)) nodes else emptyList()
        }
        return emptyList()
    }

    /** Only a temporary failure returns null. An empty list ends discovery. */
    private suspend fun queryRoomCommands(lease: ActiveSession.OwnerLease, roomJid: String): List<String>? = try {
        when (val result = activeSession.invokeIfCurrent(lease) { it.roomCallCommands(roomJid) }) {
            ActiveSession.LeaseInvocation.Stale -> emptyList()
            ActiveSession.LeaseInvocation.NotConnected -> null
            is ActiveSession.LeaseInvocation.Completed -> result.value
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (failure: Throwable) {
        if (failure.transientDiscoveryFailure()) null else emptyList()
    }

    private fun Throwable.transientDiscoveryFailure(): Boolean = when (this) {
        is WaddleException.Timeout, is WaddleException.Transport, is WaddleException.NotConnected -> true
        is WaddleException.Stanza -> condition == "remote-server-timeout"
        else -> false
    }

    suspend fun discoverExtensionCommands(): List<ExtensionCommand> {
        val lease = activeSession.captureOwnerLease() ?: return emptyList()
        stores.extensionCommandStore.commands.value?.let { return it }
        return discoveryMutex.withLock {
            if (!activeSession.isCurrent(lease)) return@withLock emptyList()
            stores.extensionCommandStore.commands.value ?: runDiscovery(lease)
        }
    }

    /** Exact-attempt discovery seam for lifecycle callers and tests. */
    internal suspend fun runDiscovery(lease: ActiveSession.OwnerLease): List<ExtensionCommand> {
        val commands = try {
            when (
                val result = activeSession.invokeIfCurrent(
                lease,
                { client -> client.discoverExtensionCommands().map { it.toDomain() } },
            )
            ) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return emptyList()
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Throwable) {
            return emptyList()
        }
        if (commands.isEmpty()) return commands
        return if (activeSession.applyIfCurrent(lease) {
                stores.extensionCommandStore.applyDiscovered(commands)
            }
        ) {
            commands
        } else {
            emptyList()
        }
    }

    suspend fun invokeExtensionCommand(
        serviceJid: String,
        node: String,
        roomJid: String?,
    ): ExtensionCommandCall = call { client ->
        client.invokeExtensionCommand(serviceJid, node, roomJid)
    }

    suspend fun submitExtensionCommandForm(
        submission: ExtensionCommandSubmission,
    ): ExtensionCommandCall = call { client ->
        client.submitExtensionCommandForm(
            serviceJid = submission.serviceJid,
            node = submission.node,
            sessionId = submission.sessionId,
            fields = submission.fields.map { it.toFfi() },
            action = submission.action.toFfi(),
            roomJid = submission.roomJid,
        )
    }

    private suspend fun call(
        op: suspend (WaddleClientInterface) -> WaddleExtensionCommandResult,
    ): ExtensionCommandCall {
        val lease = activeSession.captureOwnerLease() ?: return ExtensionCommandCall.Failed(detail = null)
        return try {
            when (val result = activeSession.invokeIfCurrent(lease, op)) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> ExtensionCommandCall.Failed(detail = null)
                is ActiveSession.LeaseInvocation.Completed -> {
                    if (activeSession.isCurrent(lease)) {
                        ExtensionCommandCall.Ok(result.value.toDomain())
                    } else {
                        ExtensionCommandCall.Failed(detail = null)
                    }
                }
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (stanza: WaddleException.Stanza) {
            ExtensionCommandCall.Failed(detail = stanza.text ?: stanza.condition)
        } catch (_: Throwable) {
            ExtensionCommandCall.Failed(detail = null)
        }
    }
}

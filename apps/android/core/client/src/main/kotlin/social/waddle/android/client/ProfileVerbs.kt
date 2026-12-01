package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleActivity
import social.waddle.client.ffi.WaddleAvatar
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleMood
import social.waddle.client.ffi.WaddleTune
import social.waddle.client.ffi.WaddleVCard4
import java.util.Locale

/** The vCard4 as Waddle may publish it: `fn` and `photo` omitted, so
 *  the server keeps the identity provider's values. */
internal fun WaddleVCard4.withoutProviderOwnedFields(): WaddleVCard4 = copy(fullName = null, photoUri = null)

/** The name a vCard4 gives its owner: FN, else the nickname; `null` when neither is set. */
internal fun remoteNameOf(vcard: WaddleVCard4?): String? =
    listOf(vcard?.fullName, vcard?.nickname).firstNotNullOfOrNull { it?.trim()?.takeIf(String::isNotEmpty) }

/**
 * Profile-publishing passthroughs (XEP-0292 vCard4, XEP-0107/0108/0118
 * status signals) plus XEP-0084 avatar fetching. The display name and
 * avatar are owned by the identity provider: the server refuses client
 * writes to them, so this layer never publishes an avatar and never
 * sends a vCard `fn` or `photo`. Same shape rules as
 * [ConversationVerbs]: never throws past the seam — every call
 * collapses to a typed [VerbResult] or `null`, and the profile store
 * stays consistent with what the server accepted.
 *
 * Every write captures one [ActiveSession.OwnerLease] before it starts.
 * FFI use and every optimistic, commit, or rollback store projection are
 * fenced by that same lease, so a slow operation racing a logout or any
 * relogin cannot use or mutate a successor account.
 */
internal class ProfileVerbs(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
) {
    /**
     * Load the signed-in account's profile: vCard4, PEP status
     * snapshot, and current avatar. Only the vCard fetch is
     * result-bearing (the UI gates publishing on a successful load,
     * web `VCardEditor` parity); the status and avatar fetches are
     * best-effort — an absent PEP node must not fail the load.
     */
    suspend fun loadSelfProfile(): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotReady
        val own = lease.ownerBareJid
        val vcard = try {
            when (val result = activeSession.invokeIfCurrent(lease) { it.fetchVcard4(own) }) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return VerbResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Throwable) {
            return VerbResult.Rejected
        }
        val stored = activeSession.applyIfCurrent(lease) {
            stores.profileStore.setSelfVcard(vcard)
            // The account's own name: its vCard FN (shared client parity).
            stores.displayNameStore.record(own, vcard?.fullName)
        }
        if (!stored) {
            return VerbResult.NotConnected
        }
        val status = try {
            when (val result = activeSession.invokeIfCurrent(lease) { it.fetchUserPepProfile(own) }) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return VerbResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Throwable) {
            null
        }
        if (status != null && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfStatus(status)
            }
        ) {
            return VerbResult.NotConnected
        }
        // Each follow-up remains bound to the original lease. A completed
        // old read cannot issue an avatar IQ through a successor client.
        resolveAvatarForLease(own, lease)
        if (!activeSession.isCurrent(lease)) return VerbResult.NotConnected
        return VerbResult.Ok
    }

    /**
     * Read a remote person's vCard4 (served over S2S) and record their
     * name (FN, else nickname) in the display-name table. Fenced by the
     * owner lease like every other call: a result that lands after a
     * logout or relogin records nothing.
     */
    suspend fun resolveRemoteName(jid: String): RemoteNameLookup {
        val lease = activeSession.captureOwnerLease() ?: return RemoteNameLookup.NotReady
        val vcard = try {
            // fetchRemoteVcard4, not fetchVcard4: only the former keeps a
            // stanza error (forbidden, service-unavailable, ...) typed
            // instead of folding it into "no vCard".
            when (val result = activeSession.invokeIfCurrent(lease) { it.fetchRemoteVcard4(jid) }) {
                ActiveSession.LeaseInvocation.Stale -> return RemoteNameLookup.Failed
                ActiveSession.LeaseInvocation.NotConnected -> return RemoteNameLookup.NotReady
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: WaddleException.Stanza) {
            return RemoteNameLookup.StanzaError
        } catch (_: Throwable) {
            return RemoteNameLookup.Failed
        }
        val name = remoteNameOf(vcard) ?: return RemoteNameLookup.NoName
        val recorded = activeSession.applyIfCurrent(lease) { stores.displayNameStore.record(jid, name) }
        return if (recorded) RemoteNameLookup.Found else RemoteNameLookup.Failed
    }

    /**
     * XEP-0084 avatar fetch honoring §4.2 for real: the store's known
     * item ids ride along on the FFI call, and when the advertised
     * metadata id is among them the FFI answers id-only WITHOUT the
     * data IQ (the spec's "MUST NOT retrieve the image data") — the
     * cached bytes are then re-marked current. A [knownId] whose bytes
     * are already cached short-circuits without touching the wire at
     * all. Fetched avatars land in the store's (bare JID → item id)
     * cache, peers included.
     */
    suspend fun fetchAvatar(jid: String, knownId: String? = null): WaddleAvatar? {
        val lease = activeSession.captureOwnerLease() ?: return null
        return (resolveAvatarForLease(jid, lease, knownId) as? AvatarLookup.Found)?.avatar
    }

    /**
     * [fetchAvatar] for the peer-avatar policy: distinguishes "nothing
     * published" (the store drops to initials) from a failure (the store
     * is left alone), and projects only through [commit] so a superseded
     * attempt cannot overwrite a newer `AvatarChanged` outcome.
     */
    suspend fun resolveAvatar(
        jid: String,
        knownId: String?,
        commit: (() -> Unit) -> Boolean,
    ): AvatarLookup {
        val lease = activeSession.captureOwnerLease() ?: return AvatarLookup.Failed
        return resolveAvatarForLease(jid, lease, knownId, commit)
    }

    private suspend fun resolveAvatarForLease(
        jid: String,
        lease: ActiveSession.OwnerLease,
        knownId: String? = null,
        commit: (() -> Unit) -> Boolean = { projection ->
            projection()
            true
        },
    ): AvatarLookup {
        val owner = normalizedBareJid(jid)
        val cached = knownId?.let { stores.profileStore.cachedAvatar(owner, it) }
        val lookup = cached?.let(AvatarLookup::Found) ?: requestAvatar(owner, lease)
        if (lookup == AvatarLookup.Failed) return lookup
        var committed = false
        val current = activeSession.applyIfCurrent(lease) {
            committed = commit {
                when (lookup) {
                    is AvatarLookup.Found -> stores.profileStore.onAvatar(lookup.avatar)
                    AvatarLookup.Absent -> stores.profileStore.clearAvatar(owner)
                    AvatarLookup.Failed -> Unit
                }
            }
        }
        return if (current && committed) lookup else AvatarLookup.Failed
    }

    /** One §4.2-aware wire fetch for [owner]; never throws. */
    private suspend fun requestAvatar(
        owner: String,
        lease: ActiveSession.OwnerLease,
        knownIds: List<String> = stores.profileStore.knownAvatarIds(owner),
    ): AvatarLookup {
        val result = try {
            when (val invocation = activeSession.invokeIfCurrent(lease) { it.requestAvatar(owner, knownIds) }) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return AvatarLookup.Failed
                // `null` = definitively no avatar.
                is ActiveSession.LeaseInvocation.Completed -> invocation.value ?: return AvatarLookup.Absent
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Throwable) {
            // The FFI throws for a FAILED lookup (not connected, timeout,
            // transient stanza error): keep whatever avatar is held.
            return AvatarLookup.Failed
        }
        // An id-only result means the FFI skipped the data fetch: the
        // bytes for that id are, by construction, in the cache we
        // handed it — re-mark them current. Keyed by the requested
        // owner so display lookups hit whatever form the wire echoed.
        val avatar = result.avatar ?: stores.profileStore.cachedAvatar(owner, result.id)
        if (avatar != null) return AvatarLookup.Found(avatar.copy(jid = owner))
        // Id-only, but the bytes were evicted while the IQ was in flight:
        // ask once more without known ids so the data comes back.
        return if (knownIds.isEmpty()) AvatarLookup.Failed else requestAvatar(owner, lease, emptyList())
    }

    /**
     * XEP-0292: publish the account's user-editable vCard4 fields,
     * applied optimistically — the store shows the new value immediately
     * and rolls back to the previous one when the publish fails (web
     * `VCardEditor` parity). `fn` and `photo` are never sent: the server
     * keeps the identity provider's values. Lease-gated like every other write: a rollback racing a logout or
     * relogin must not park pre-logout state into the next session.
     */
    suspend fun publishProfile(vcard: WaddleVCard4): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotReady
        return publishProfileWithLease(lease, vcard)
    }

    /**
     * Exact-lease implementation of [publishProfile]. Keeping this separate
     * lets the lifecycle suite prove that an operation parked with a retired
     * lease cannot select or mutate a successor account.
     */
    internal suspend fun publishProfileWithLease(
        lease: ActiveSession.OwnerLease,
        vcard: WaddleVCard4,
    ): VerbResult {
        // No live client → nothing to publish, and more importantly no
        // optimistic write: inside login()'s bump→clear window the
        // client is provably null, and capturing `previous` there would
        // let the rollback resurrect the OLD account's vCard into the
        // freshly seeded stores.
        if (!hasLiveClient(lease)) return VerbResult.NotConnected
        val wire = vcard.withoutProviderOwnedFields()
        var previous: WaddleVCard4? = null
        if (!activeSession.applyIfCurrent(lease) {
                val prior = stores.profileStore.selfVcard.value
                previous = prior
                // The provider-owned name and photo stay as last loaded.
                stores.profileStore.setSelfVcard(wire.copy(fullName = prior?.fullName, photoUri = prior?.photoUri))
            }
        ) {
            return VerbResult.NotConnected
        }
        val result = unitVerb(lease) { it.publishVcard4(wire) }
        if (result == VerbResult.Ok) {
            // A completed old call must not be reported as committed after
            // its account attempt has been retired.
            return if (activeSession.applyIfCurrent(lease) {}) VerbResult.Ok else VerbResult.NotConnected
        }
        // The optimistic value belongs only to this exact attempt.  A
        // stale rollback must not overwrite a successor's profile.
        activeSession.applyIfCurrent(lease) { stores.profileStore.setSelfVcard(previous) }
        return result
    }

    /** XEP-0107: publish a mood; the store reflects it on success. */
    suspend fun setMood(kind: String, text: String?): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val result = unitVerb(lease) { it.publishMood(kind, text) }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfMood(WaddleMood(kind = kind, text = text))
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** XEP-0107 §2.2: retract the mood via the empty payload. */
    suspend fun clearMood(): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val result = unitVerb(lease) { it.retractMood() }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfMood(null)
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** XEP-0108: publish an activity; the store reflects it on success. */
    suspend fun setActivity(general: String, specific: String?, text: String?): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val lang = Locale.getDefault().toLanguageTag()
        val result =
            unitVerb(lease) {
                it.publishActivity(general, specific, text, lang)
            }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfActivity(
                    WaddleActivity(general = general, specific = specific, text = text),
                )
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** XEP-0108: retract the activity via the empty payload. */
    suspend fun clearActivity(): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val result = unitVerb(lease) { it.retractActivity() }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfActivity(null)
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** XEP-0118: publish a tune; the store reflects it on success. */
    suspend fun publishTune(tune: WaddleTune): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val result = unitVerb(lease) { it.publishTune(tune) }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfTune(tune)
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** XEP-0118 §3.2: stop publishing via the empty payload. */
    suspend fun clearTune(): VerbResult {
        val lease = activeSession.captureOwnerLease() ?: return VerbResult.NotConnected
        val result = unitVerb(lease) { it.retractTune() }
        if (result == VerbResult.Ok && !activeSession.applyIfCurrent(lease) {
                stores.profileStore.setSelfTune(null)
            }
        ) {
            return VerbResult.NotConnected
        }
        return result
    }

    /** Unit-returning FFI verb shape: the profile publishes signal
     *  refusal by throwing `WaddleException` instead of returning
     *  false, so success is simply "did not throw". */
    /** Confirm that an optimistic projection has a live owner-bound client. */
    private suspend fun hasLiveClient(lease: ActiveSession.OwnerLease): Boolean = when (
        activeSession.invokeIfCurrent(lease) { Unit }
    ) {
        ActiveSession.LeaseInvocation.Stale,
        ActiveSession.LeaseInvocation.NotConnected,
        -> false
        is ActiveSession.LeaseInvocation.Completed -> true
    }

    private suspend fun unitVerb(
        lease: ActiveSession.OwnerLease,
        op: suspend (WaddleClientInterface) -> Unit,
    ): VerbResult {
        return try {
            when (activeSession.invokeIfCurrent(lease, op)) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return VerbResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> Unit
            }
            VerbResult.Ok
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Throwable) {
            VerbResult.Rejected
        }
    }
}

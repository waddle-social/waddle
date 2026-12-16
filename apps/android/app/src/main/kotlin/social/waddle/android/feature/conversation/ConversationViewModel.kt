package social.waddle.android.feature.conversation

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.LINK_PREVIEW_LOOKUP_TIMEOUT_MS
import social.waddle.android.client.MentionCandidate
import social.waddle.android.client.MentionRef
import social.waddle.android.client.MessageSendExtras
import social.waddle.android.client.NotifySettingsResult
import social.waddle.android.client.StickerItem
import social.waddle.android.client.StickerSendRef
import social.waddle.android.client.UploadResult
import social.waddle.android.client.VerbResult
import social.waddle.android.client.XmppEvent
import social.waddle.android.client.composeMarkdown
import social.waddle.android.client.directoryMentionCandidatesOf
import social.waddle.android.client.firstEligibleHttpsUrl
import social.waddle.android.client.linkPreviewSendToken
import social.waddle.android.client.prefs.SharedFileRef
import social.waddle.android.client.prefs.TimelineDirection
import social.waddle.android.client.store.TimelineItem
import social.waddle.android.client.store.UnreadStore
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleUserSearchEntry
import java.time.Instant

/**
 * Shared timeline/composer wiring for channels and DMs: store-backed
 * rows plus optimistic pending sends ([PendingSendTracker]), the
 * composer mode machine ([ComposerController]), single-flight budgeted
 * MAM paging, and unread clearing while the conversation is on screen.
 */
open class ConversationViewModel(
    private val conversationJid: String,
    /** Public: the screen picks carrier-specific copy (room vs DM). */
    val isGroupchat: Boolean,
    timeline: StateFlow<List<TimelineItem>>,
    events: SharedFlow<XmppEvent>,
    private val unreadStore: UnreadStore,
    private val io: ConversationIo,
    typingNames: Flow<List<String>> = emptyFlow(),
    // Must emit (combine stalls on a never-emitting source).
    pinnedIds: Flow<Set<String>> = flowOf(emptySet()),
    /**
     * Non-null when this screen shows ONE thread: rows filter to the
     * thread, and every send targets it (XEP-0201). Null = the main
     * feed, which hides thread replies behind reply-count chips.
     */
    private val threadId: String? = null,
    /** `@` popover candidates; empty (the default) hides mention UI. */
    mentionCandidates: Flow<List<MentionCandidate>> = flowOf(emptyList()),
    /**
     * XEP-0055 directory search behind the `@` popover, so people with no
     * MUC presence (rooms) or anyone besides the peer (DMs) can be
     * mentioned; `null` disables it. A `null` answer (offline/failed)
     * falls back to [mentionCandidates].
     */
    private val mentionDirectorySearch: (suspend (String) -> List<WaddleUserSearchEntry>?)? = null,
    /**
     * MUC occupant presence keyed by nick, for XEP-0317 hats /
     * XEP-0045 authority badges on message rows. Empty for DMs.
     */
    occupantPresence: Flow<Map<String, WaddlePresence>> = flowOf(emptyMap()),
    /**
     * Current room nick → real bare JID (occupant presence), for typing
     * avatars. Timeline rows carry their own stamped author JID. Empty for DMs.
     */
    occupantJids: Flow<Map<String, String>> = flowOf(emptyMap()),
    /**
     * Bare JIDs the server declares as bots (room bot list + bot hat),
     * for the BOT badge on message rows. Empty for DMs.
     */
    botJids: Flow<Set<String>> = flowOf(emptySet()),
    /** XEP-0492 effective mode (store fallback resolved to §3 default). */
    notifyMode: Flow<WaddleNotifyMode> = flowOf(WaddleNotifyMode.ALWAYS),
    /**
     * XEP-0425 gating: whether the own occupant may moderate others'
     * messages (rooms feed this from the self-presence affiliation/
     * role; DMs never emit true). UI gating only — the server
     * re-checks moderator privileges on every request.
     */
    canModerate: Flow<Boolean> = flowOf(false),
    /**
     * XEP-0045 §7.5: the own occupant is a visitor and cannot post (a
     * moderated room such as an announcement room). Rooms feed this from
     * the self-presence role; DMs never emit true.
     */
    noVoice: Flow<Boolean> = flowOf(false),
    /**
     * Chat or social layout (web `waddle:scroll-direction`). A StateFlow:
     * the first state already carries the layout, so it never flips.
     */
    timelineDirection: StateFlow<TimelineDirection> = MutableStateFlow(TimelineDirection.CHAT),
    private val uploader: AttachmentUploader? = null,
    private val pageSize: UInt = PAGE_SIZE,
    private val historyPageBudget: Int = HISTORY_PAGE_BUDGET,
    private val clock: () -> Long = System::currentTimeMillis,
    /**
     * Reading a conversation must also retire its shade notification —
     * otherwise a notification for content read in-app lingers, and its
     * retained MessagingStyle history re-surfaces already-read messages
     * alongside the next backgrounded arrival.
     */
    private val onConversationRead: suspend (String) -> Unit = {},
    /** The signed-in account's bare JID (own-row avatars, mention highlight). */
    private val selfBareJid: String? = null,
    /**
     * Where the feed is derived. Off the main thread in production: the
     * derivation walks every loaded row on each change.
     */
    feedDispatcher: CoroutineDispatcher = Dispatchers.Default,
    /**
     * The session's display names (#2917): thread and reply labels, and
     * directory popover rows. Rows on screen read them from composition.
     */
    private val displayNames: StateFlow<DisplayNames> = MutableStateFlow(DisplayNames.EMPTY),
    /** Rooms: unread replies and mentions per thread id, for the reply cards and overview. */
    threadAttention: Flow<Map<String, ThreadAttention>> = flowOf(emptyMap()),
) : ViewModel() {
    private val tracker = PendingSendTracker()
    private val composer = ComposerController(conversationJid, isGroupchat, threadId) { displayNames.value }
    private val history = MutableStateFlow(HistoryState())

    @Volatile
    private var visible = false

    /**
     * Web `isPinnedAtEdge` parity: displayed markers dispatch only
     * while the timeline is scrolled to the newest message — a user
     * reading old history must not mark below-the-fold arrivals read.
     * Conversations open at the newest edge, hence the true default.
     */
    @Volatile
    private var atNewestEdge = true

    private val typingNotifier = ComposerTypingNotifier(
        scope = viewModelScope,
        sendState = { state -> io.sendChatState(state, threadId) },
    )

    /** Peers currently composing in this conversation (XEP-0085). */
    val typing: StateFlow<List<String>> =
        typingNames.stateIn(viewModelScope, SharingStarted.Eagerly, emptyList())

    /** XEP-0372 `@` autocomplete candidates for the composer popover. */
    val mentionCandidates: StateFlow<List<MentionCandidate>> =
        mentionCandidates.stateIn(viewModelScope, SharingStarted.Eagerly, emptyList())

    /** The composer's active `@` query; null when no mention token is armed. */
    private val mentionQuery = MutableStateFlow<String?>(null)

    private val _mentionDirectoryHits = MutableStateFlow<Map<String, List<MentionCandidate>>>(emptyMap())

    /**
     * XEP-0055 directory popover rows per `@` query, cached for this room
     * (own JID excluded). The composer shows only the current query's
     * entry, so a stale answer never surfaces.
     */
    val mentionDirectoryHits: StateFlow<Map<String, List<MentionCandidate>>> = _mentionDirectoryHits

    /** The composer's active `@` query changed (`null` = no token armed). */
    fun onMentionQueryChanged(query: String?) {
        mentionQuery.value = query
    }

    /** Occupant presence by nick (hats + authority badges on rows). */
    val authorPresence: StateFlow<Map<String, WaddlePresence>> =
        occupantPresence.stateIn(viewModelScope, SharingStarted.Eagerly, emptyMap())

    /** The composer is replaced by a read-only notice. */
    val cannotPost: StateFlow<Boolean> =
        noVoice.stateIn(viewModelScope, SharingStarted.Eagerly, false)

    /** Declared bots of this room (normalized bare JIDs); badges their rows. */
    val declaredBotJids: StateFlow<Set<String>> =
        botJids.stateIn(viewModelScope, SharingStarted.Eagerly, emptySet())

    /** Current room nick → real bare JID; names typists' avatars. */
    val authorJids: StateFlow<Map<String, String>> =
        occupantJids.stateIn(viewModelScope, SharingStarted.Eagerly, emptyMap())

    /**
     * Real bare JID behind a typing-indicator name: the room nick's
     * mapping, or the DM peer itself. `null` = unknown (initials).
     */
    fun typingAuthorJid(name: String): String? =
        if (isGroupchat) authorJids.value[name] else conversationJid

    /**
     * Incoming rows still unread when the screen opened: where the
     * "unread" divider sits for as long as the screen stays open. Read
     * before [onConversationVisible] clears the count.
     */
    private val unreadAtOpen: Int =
        if (threadId == null) unreadStore.counts.value[conversationJid] ?: 0 else 0

    /** The divider stays on the first unread message for this visit. */
    private val unreadAnchor = UnreadAnchor(unreadAtOpen, openedAt = Instant.ofEpochMilli(clock()))

    val uiState: StateFlow<ConversationUiState> =
        combine(
            timeline,
            tracker.pending,
            history,
            combine(pinnedIds, canModerate, timelineDirection, displayNames, threadAttention, ::FeedChrome),
        ) { items, unconfirmed, load, chrome ->
            val pins = chrome.pins
            val names = chrome.names
            val attention = if (threadId == null) {
                withArchivedMentions(chrome.attention, items, selfBareJid)
            } else {
                emptyMap()
            }
            val newestFirst = chrome.direction == TimelineDirection.SOCIAL
            ConversationUiState(
                entries = feedEntriesOf(
                    items = items,
                    pending = unconfirmed,
                    context = FeedContext(
                        threadId = threadId,
                        selfBareJid = selfBareJid,
                        pinnedIds = pins,
                        unreadAtOpen = unreadAtOpen,
                        unreadAnchor = unreadAnchor,
                        newestHistoryLoaded = load.newestLoaded,
                        newestFirst = newestFirst,
                        names = names,
                        threadAttention = attention,
                    ),
                ),
                newestFirst = newestFirst,
                isLoadingOlder = load.inFlight,
                reachedHistoryStart = load.reachedStart,
                awaitingFirstPage = !load.settled,
                pinnedIds = pins,
                canPin = io.canPin,
                canModerate = chrome.moderate,
                threads = if (threadId == null) {
                    threadSummariesOf(items, attention) { authorNameOf(it, names, isGroupchat) }
                } else {
                    emptyList()
                },
                threadAttention = attention,
            )
        }.flowOn(feedDispatcher).stateIn(
            viewModelScope,
            SharingStarted.Eagerly,
            ConversationUiState(newestFirst = timelineDirection.value == TimelineDirection.SOCIAL),
        )

    /** Normal sends vs editing an existing own message (XEP-0308). */
    val composerMode: StateFlow<ComposerMode> = composer.mode

    /** True on thread screens: a thread inherits its parent conversation's settings. */
    val isThread: Boolean get() = threadId != null

    /** The peer of a 1:1 conversation (or of its thread); `null` in rooms. */
    val dmPeerJid: String? get() = conversationJid.takeIf { !isGroupchat }

    private val _actionFailures = MutableSharedFlow<VerbResult.Failure>(extraBufferCapacity = 4)

    /** Fired when a conversation action (reaction, retraction, pin/unpin) is refused. */
    val actionFailures: SharedFlow<VerbResult.Failure> = _actionFailures

    /** XEP-0492: the conversation's current effective notification mode. */
    val notifyMode: StateFlow<WaddleNotifyMode> =
        notifyMode.stateIn(viewModelScope, SharingStarted.Eagerly, WaddleNotifyMode.ALWAYS)

    private val _notifySettingsMismatch = MutableSharedFlow<Unit>(extraBufferCapacity = 1)

    /**
     * XEP-0060 `precondition-not-met` on a mode publish: the bookmark
     * node exists with an incompatible config. Distinct from
     * [actionFailures] so the screen can show a specific message.
     */
    val notifySettingsMismatch: SharedFlow<Unit> = _notifySettingsMismatch

    private val _uploadState = MutableStateFlow<UploadState>(UploadState.Idle)

    /** XEP-0363 attachment upload progress for the composer banner. */
    val uploadState: StateFlow<UploadState> = _uploadState

    init {
        viewModelScope.launch {
            timeline.collect { items ->
                tracker.pruneAgainst(storedIdentityIdsOf(items))
                // New rows arriving while the conversation is on screen
                // AND scrolled to the newest edge count as read (the
                // marker path dedupes repeats). Guarded: a marker failure
                // must not kill the pruning collector. Thread screens
                // never mark (see onConversationVisible).
                if (visible && atNewestEdge && threadId == null) {
                    runCatching { io.markDisplayed() }
                }
            }
        }
        viewModelScope.launch {
            io.ensureJoined()
            refreshRoomBots()
            loadOlder()
        }
        viewModelScope.launch { events.collect(::onEvent) }
        mentionDirectorySearch?.let { search ->
            viewModelScope.launch { mentionQuery.collectLatest { query -> searchMentionDirectory(search, query) } }
        }
    }

    /**
     * Debounced XEP-0055 lookup for one `@` query. Runs under
     * `collectLatest`, so a newer query cancels this one; cached queries
     * skip the wire, and failures cache nothing (the popover keeps the
     * occupants and the next keystroke retries).
     */
    private suspend fun searchMentionDirectory(
        search: suspend (String) -> List<WaddleUserSearchEntry>?,
        query: String?,
    ) {
        if (query.isNullOrEmpty() || query in _mentionDirectoryHits.value) return
        delay(MENTION_SEARCH_DEBOUNCE_MS)
        val entries = try {
            search(query)
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Exception) {
            null
        } ?: return
        val hits = directoryMentionCandidatesOf(entries, selfBareJid, displayNames.value)
        _mentionDirectoryHits.update { it + (query to hits) }
    }

    private suspend fun onEvent(event: XmppEvent) {
        when (event) {
            is XmppEvent.DeliveryAcked -> tracker.onDeliveryAcked(event.stanzaId)
            is XmppEvent.DeliveryFailed -> tracker.onDeliveryFailed(event.stanzaId)
            is XmppEvent.MessageRejected -> tracker.onMessageRejected(event.stanzaId, event.reason)
            // Reconnect catch-up: refetch the newest page.
            XmppEvent.SessionReady -> {
                // A join tapped before the first Ready only persisted
                // its intent; re-ensure it here so the open screen goes
                // live without waiting for a reconnect (no-op when
                // already joined).
                io.ensureJoined()
                refreshRoomBots()
                refreshHistory()
            }
            else -> Unit
        }
    }

    /** Fire and forget: the bot list may take up to the IQ timeout and must not hold history. */
    private fun refreshRoomBots() {
        viewModelScope.launch { io.refreshRoomBots() }
    }

    /** Fetch the next older MAM page; single-flight and budgeted. */
    fun loadOlder() {
        val state = history.value
        if (state.inFlight || state.reachedStart || state.pagesFetched >= historyPageBudget) return
        history.value = state.copy(inFlight = true)
        viewModelScope.launch {
            val page = io.fetchHistory(pageSize, history.value.oldestMamId)
            history.update { current ->
                if (page == null) {
                    current.copy(inFlight = false, settled = true)
                } else {
                    HistoryState(
                        inFlight = false,
                        reachedStart = page.isComplete || page.messages.isEmpty(),
                        oldestMamId = page.firstId ?: current.oldestMamId,
                        pagesFetched = current.pagesFetched + 1,
                        newestLoaded = true,
                        settled = true,
                    )
                }
            }
        }
    }

    /**
     * Optimistic send: append a pending row and dispatch it. [mentions]
     * carry code-point offsets over `body.trim()` (the composer computes
     * them against the same trim). Markdown the user typed is converted
     * into XEP-0394 markup spans at this boundary ([composeMarkdown]);
     * the pending row and the wire both carry the CLEAN body.
     */
    fun send(body: String, mentions: List<MentionRef> = emptyList()) {
        val text = body.trim()
        if (text.isEmpty()) return
        val mode = composer.mode.value
        if (mode is ComposerMode.Editing) {
            // XEP-0308 corrections keep their mention refs (offsets over
            // `text`, like a normal send) but carry no markup: the
            // edited text is sent verbatim.
            composer.cancelEdit()
            viewModelScope.launch { sendCorrection(mode, text, mentions) }
            return
        }
        val composed = composeMarkdown(text, mentions)
        val extras = composer.extrasFor(
            mode,
            mentions = composed.mentions,
            markup = composed.markup,
        )
        if (mode is ComposerMode.Replying) composer.cancelReply()
        val message = tracker.append(composed.body, extras, clock())
        viewModelScope.launch { dispatch(message) }
    }

    /**
     * Web `sendGif` parity: the selected GIF's `original.url` goes out
     * as a PLAIN body (no markup, no link-preview lookup) — receivers
     * render it via the lone-image-URL rule.
     */
    fun sendGif(url: String) {
        if (url.isBlank()) return
        val mode = composer.mode.value
        val extras = composer.extrasFor(mode)
        if (mode is ComposerMode.Replying) composer.cancelReply()
        val message = tracker.append(url, extras, clock())
        viewModelScope.launch { dispatch(message, lookupPreview = false) }
    }

    /**
     * XEP-0449 sticker send: the body is the sticker's mandatory
     * lang-less desc (the non-supporting-client fallback), the extras
     * carry the `<sticker/>` pack ref plus the image as an inline
     * shared file with desc/hashes, and — like [sendGif] — no
     * link-preview lookup runs (the body is not a URL).
     */
    fun sendSticker(item: StickerItem, packId: String) {
        val url = item.sources.firstOrNull() ?: return
        if (item.desc.isBlank()) return
        val mode = composer.mode.value
        val ref = StickerSendRef(
            packId = packId,
            desc = item.desc,
            url = url,
            mediaType = item.mediaType,
            sizeBytes = item.sizeBytes,
            width = item.width,
            height = item.height,
            hashes = item.hashes,
        )
        val extras = (composer.extrasFor(mode) ?: MessageSendExtras()).copy(sticker = ref)
        if (mode is ComposerMode.Replying) composer.cancelReply()
        val message = tracker.append(item.desc, extras, clock())
        viewModelScope.launch { dispatch(message, lookupPreview = false) }
    }

    private suspend fun sendCorrection(mode: ComposerMode.Editing, text: String, mentions: List<MentionRef>) {
        val result = runCatching {
            io.sendCorrection(mode.targetId, text, mode.threadId, mentions)
        }.getOrDefault(VerbResult.Rejected)
        if (result is VerbResult.Ok) {
            typingNotifier.onMessageSent()
        } else {
            composer.restoreFailedEdit(mode, text, mentions)
        }
    }

    private suspend fun dispatch(
        message: PendingMessage,
        wireBody: String = message.body,
        lookupPreview: Boolean = true,
    ) {
        val extras = if (lookupPreview) {
            withLinkPreviewToken(message.extras, wireBody)
        } else {
            message.extras
        }
        val result = io.send(wireBody, extras)
        // Delivered (or queued for replay): typing ended with content,
        // not a pause — emit `active` (web parity).
        if (tracker.onSendResult(message.localId, result)) typingNotifier.onMessageSent()
    }

    /**
     * Web composer parity: when the outgoing body carries an eligible
     * HTTPS URL, resolve a `urn:waddle:link-preview:0` token within the
     * web's 2 s lookup budget and attach it — the send NEVER blocks
     * longer and proceeds without a preview on any failure or expiry.
     */
    private suspend fun withLinkPreviewToken(
        extras: MessageSendExtras?,
        wireBody: String,
    ): MessageSendExtras? {
        val url = firstEligibleHttpsUrl(wireBody) ?: return extras
        val lookup = withTimeoutOrNull(LINK_PREVIEW_LOOKUP_TIMEOUT_MS) {
            runCatching { io.lookupLinkPreview(url) }.getOrNull()
        }
        val token = linkPreviewSendToken(lookup, clock()) ?: return extras
        return (extras ?: MessageSendExtras()).copy(linkPreviewToken = token)
    }

    /** The composer's text changed: drive the XEP-0085 state machine. */
    fun onDraftChanged() {
        typingNotifier.onTyping()
    }

    /**
     * Upload a picked document (XEP-0363) and send it as a files-only
     * message (empty wire body, XEP-0447 metadata — web parity); the
     * optimistic row shows the file name.
     */
    fun sendAttachment(uri: android.net.Uri) {
        val up = uploader ?: return
        if (_uploadState.value == UploadState.Uploading) return
        _uploadState.value = UploadState.Uploading
        viewModelScope.launch {
            when (val result = runCatching { up.upload(uri) }.getOrElse { UploadResult.Failed }) {
                is UploadResult.Done -> dispatchUploaded(result.file)
                UploadResult.TooLarge -> _uploadState.value = UploadState.TooLarge
                UploadResult.Failed -> _uploadState.value = UploadState.Failed
            }
        }
    }

    private suspend fun dispatchUploaded(file: SharedFileRef) {
        _uploadState.value = UploadState.Idle
        val mode = composer.mode.value
        val extras = composer.extrasFor(mode, files = listOf(file))
        if (mode is ComposerMode.Replying) composer.cancelReply()
        val message = tracker.append(file.name ?: file.url, extras, clock())
        dispatch(message, wireBody = "")
    }

    /** Dismiss a failed-upload banner. */
    fun clearUploadState() {
        if (_uploadState.value != UploadState.Uploading) {
            _uploadState.value = UploadState.Idle
        }
    }

    /**
     * XEP-0444 chip/sheet toggle. The replacement set is computed by
     * the session manager INSIDE its reaction mutex — computing it here
     * would read a stale base while a prior send holds the lock, and
     * the full-set replace semantics would erase the queued toggle.
     */
    fun toggleReaction(item: TimelineItem, emoji: String) {
        val target = actionTargetIdOf(item) ?: return
        launchVerb { io.toggleReaction(target, emoji) }
    }

    /** Enter reply mode targeting [item] (XEP-0461). */
    fun startReply(item: TimelineItem) = composer.startReply(item)

    fun cancelReply() = composer.cancelReply()

    /** See the top-level [threadIdFor]. */
    fun threadIdFor(item: TimelineItem): String = threadIdFor(item, isGroupchat)

    /** Enter edit mode for an own, non-tombstoned message. */
    fun startEdit(item: TimelineItem) = composer.startEdit(item)

    fun cancelEdit() = composer.cancelEdit()

    /** XEP-0424 retraction of an own message. */
    fun retract(item: TimelineItem) {
        if (!item.isMine || item.tombstone != null) return
        val target = actionTargetIdOf(item) ?: return
        launchVerb { io.sendRetraction(target) }
    }

    /**
     * XEP-0425: ask the room to moderate (remove) ANOTHER user's
     * message. Own messages go through [retract] instead; the sheet
     * offers this action only when [ConversationUiState.canModerate]
     * (self-presence owner/admin/moderator), and the server enforces
     * moderator privileges regardless.
     */
    fun moderate(item: TimelineItem) {
        if (item.isMine || item.tombstone != null) return
        val target = actionTargetIdOf(item) ?: return
        launchVerb { io.sendModeration(target, null) }
    }

    /**
     * `urn:waddle:pin:0` room pin toggle. The server gates on
     * Owner/Admin affiliation; a refusal surfaces instead of failing
     * silently (the action is offered to every member because the
     * client does not track its own affiliation yet).
     */
    fun setPinned(item: TimelineItem, pinned: Boolean) {
        val target = actionTargetIdOf(item) ?: return
        launchVerb { io.setPinned(target, pinned) }
    }

    /** Fire a conversation verb; refusals surface via [actionFailures]. */
    private fun launchVerb(verb: suspend () -> VerbResult) {
        viewModelScope.launch {
            val result = runCatching { verb() }.getOrDefault(VerbResult.Rejected)
            if (result is VerbResult.Failure) _actionFailures.tryEmit(result)
        }
    }

    /**
     * XEP-0492: publish [mode] for this conversation. The store
     * reconciles on success (so [notifyMode] updates); refusals map
     * onto the shared failure snackbars, except the node-config
     * mismatch which gets its own signal.
     */
    fun setNotificationMode(mode: WaddleNotifyMode) {
        viewModelScope.launch {
            val result = try {
                io.setNotificationMode(mode)
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: Throwable) {
                NotifySettingsResult.Rejected
            }
            when (result) {
                NotifySettingsResult.Ok -> Unit
                NotifySettingsResult.NodeConfigMismatch -> _notifySettingsMismatch.tryEmit(Unit)
                NotifySettingsResult.NotConnected -> _actionFailures.tryEmit(VerbResult.NotConnected)
                NotifySettingsResult.Rejected -> _actionFailures.tryEmit(VerbResult.Rejected)
            }
        }
    }

    /** See the top-level [actionTargetIdOf]. */
    fun actionTargetIdOf(item: TimelineItem): String? =
        actionTargetIdOf(item, isGroupchat, conversationJid)

    /** Re-send a failed optimistic message (reply/thread extras kept). */
    fun retry(localId: Long) {
        val message = tracker.takeRetry(localId) ?: return
        val retried = tracker.append(message.body, message.extras, clock())
        viewModelScope.launch {
            // Files-only sends carry an empty wire body (the row shows
            // the file name); everything else resends its body.
            val wireBody = if (message.extras?.sharedFiles.orEmpty().isNotEmpty()) "" else retried.body
            dispatch(retried, wireBody)
        }
    }

    /**
     * The conversation is on screen: suppress and clear unread counts.
     * Thread screens do NEITHER — they share the parent conversation's
     * jid, so claiming the active marker would fight the feed screen
     * underneath, and marking displayed would read messages the user
     * has never seen in the main feed.
     */
    fun onConversationVisible() {
        visible = true
        io.recordConversationSeen()
        if (threadId != null) {
            // Opening a thread is how its replies are read; the feed's
            // markers never cover them.
            if (isGroupchat) viewModelScope.launch { runCatching { io.markThreadRead(threadId) } }
            return
        }
        unreadStore.setActiveConversation(conversationJid)
        unreadStore.clear(conversationJid)
        viewModelScope.launch { runCatching { onConversationRead(conversationJid) } }
        if (atNewestEdge) {
            viewModelScope.launch { runCatching { io.markDisplayed() } }
        }
    }

    /** The list crossed the newest-edge boundary (see [atNewestEdge]). */
    fun onAtNewestEdgeChanged(atEdge: Boolean) {
        val crossedIntoLive = !atNewestEdge && atEdge
        atNewestEdge = atEdge
        if (crossedIntoLive && visible && threadId == null) {
            // Scrolling back down to live reads everything above it.
            viewModelScope.launch { runCatching { io.markDisplayed() } }
        }
    }

    fun onConversationHidden() {
        visible = false
        if (threadId != null) return
        unreadStore.clearActiveConversationIf(conversationJid)
    }

    private fun refreshHistory() {
        if (history.value.inFlight) return
        history.value = HistoryState()
        loadOlder()
    }

    /** The feed's non-row inputs, combined as one flow. */
    private data class FeedChrome(
        val pins: Set<String>,
        val moderate: Boolean,
        val direction: TimelineDirection,
        val names: DisplayNames,
        val attention: Map<String, ThreadAttention>,
    )

    private data class HistoryState(
        val inFlight: Boolean = false,
        val reachedStart: Boolean = false,
        /** RSM `before` cursor: the mam id of the oldest fetched row. */
        val oldestMamId: String? = null,
        val pagesFetched: Int = 0,
        /** A page fetched from the newest end has landed (paging starts there). */
        val newestLoaded: Boolean = false,
        /** The first fetch answered (a page or a failure): the empty state may show. */
        val settled: Boolean = false,
    )

    private companion object {
        const val PAGE_SIZE = 50u

        /** Keystroke settle time before an `@` query hits the directory. */
        const val MENTION_SEARCH_DEBOUNCE_MS = 200L

        /** Scroll-back budget per screen (50 · 20 = 1000 messages). */
        const val HISTORY_PAGE_BUDGET = 20
    }
}

import Foundation

extension SessionCoordinator {
    /// Sends a sticker of one of the account's packs, through the same
    /// queue as any message.
    @discardableResult
    public func send(
        _ sticker: Sticker,
        from pack: StickerPack,
        in conversation: ConversationID,
        reply: ReplyContext? = nil,
        thread: String? = nil
    ) async -> String? {
        guard let composed = MessageComposer.compose(sticker, from: pack, reply: reply, thread: thread) else { return nil }
        return await send(composed, preview: sticker.text, in: conversation)
    }

    /// `preview` is what the conversation list shows for a 1:1 send.
    func send(
        _ composed: (body: String, options: OutboundOptions),
        preview: String,
        in conversation: ConversationID,
        onQueued: @MainActor @Sendable () -> Void = { /* the caller keeps no draft to clear */ }
    ) async -> String? {
        guard !isStopped else { return nil }
        // A room the account left takes nothing from this device until it
        // is joined again; the room would refuse the message.
        if conversation.isRoom, directory.hasLeft(conversation.jid) { return nil }
        return await performanceSignposts.withAsyncInterval(.sendMessage) {
            noteActivity()
            var options = composed.options
            options.chatStateActive = sendsChatStates
            // A sticker's text is its pack's description, not something the
            // sender typed, so nothing in it is taken as a mention.
            if options.sticker == nil {
                options.mentionDirectory = mentionDirectory(for: conversation)
            }
            let message = withThreadParent(OutboundMessage(
                clientID: Self.makeClientID(),
                conversation: conversation,
                body: composed.body,
                options: options
            ))
            timelines.insertLocalEcho(localEcho(of: message), in: conversation)
            if conversation.kind == .direct {
                let action = MeAction.presentation(ofBody: preview, actor: names.name(of: account.jid))
                directory.touchDirect(conversation.jid, at: Date(), preview: action ?? preview)
            }
            stopTyping(in: conversation)
            enqueue(message)
            onQueued()
            await flushOutboundQueue()
            return message.clientID
        }
    }

    /// Re-sends a failed own message under its original id.
    public func retry(clientID: String) async {
        guard let failed = failedOutbound[clientID] else { return }
        let bouncedRetry = deliveries.wasBounced(clientID)
        failedOutbound[clientID] = nil
        retryingOutboundIDs.insert(clientID)
        enqueue(failed)
        if bouncedRetry, status.connection == .online {
            // The reused id can receive a delayed ack from the bounced
            // attempt. Retire that stream before sending the retry so the
            // old ack cannot settle the new attempt.
            await resetStaleConnection()
            return
        }
        await flushOutboundQueue()
    }

    /// Drops a failed or queued own message.
    public func discard(clientID: String, in conversation: ConversationID) {
        outboundQueue.removeAll { $0.clientID == clientID }
        retryingOutboundIDs.remove(clientID)
        resetBeforeRetryIDs.remove(clientID)
        failedOutbound[clientID] = nil
        sentOutbound[clientID] = nil
        sentOrder.removeAll { $0 == clientID }
        deliveries.forget(clientID)
        timelines.removeLocalEcho(id: clientID, in: conversation)
        persistOutbox()
    }

    /// Sends queued messages in order. A transient failure stops the drain
    /// and keeps the message at the head for the next ready session.
    func flushOutboundQueue() async {
        guard canFlushOutboundQueue, !isFlushing else { return }
        isFlushing = true
        defer {
            isFlushing = false
            if canFlushOutboundQueue, !outboundQueue.isEmpty {
                Task { [weak self] in await self?.flushOutboundQueue() }
            }
        }
        while canFlushOutboundQueue, var next = outboundQueue.first {
            // A send whose sub-thread parent was not known yet takes it now.
            next = withThreadParent(next)
            outboundQueue[0] = next
            if resetBeforeRetryIDs.remove(next.clientID) != nil {
                await resetStaleConnection()
                return
            }
            retryingOutboundIDs.remove(next.clientID)
            deliveries.began(next.clientID)
            let sendEpoch = connectionEpoch
            let attempt = takeOutboundAttempt(&next)
            let outcome = await port.send(attempt)
            let remainsTracked = outboundQueue.contains { $0.clientID == next.clientID }
                || failedOutbound[next.clientID] != nil
                || sentOutbound[next.clientID] != nil
                || deliveries.state(of: next.clientID) != nil
            // The user may discard a failed item while the port call is
            // suspended. Do not let its late result recreate that message.
            guard remainsTracked else { continue }
            // A retry may have been queued while this attempt was suspended.
            // Ignore the earlier continuation; the queued retry owns the id.
            guard !retryingOutboundIDs.contains(next.clientID) else {
                persistOutbox()
                return
            }
            deliveries.outcome(outcome, for: next.clientID)
            // Act on the settled state: an ack or failure that arrived while
            // the send was suspended outranks the call's own result.
            let state = deliveries.state(of: next.clientID)
            if state == .acknowledged {
                timelines.setLinkPreviewOnLocalEcho(of: next, preview: attempt.options.linkPreview?.preview)
                sentMessageAcknowledged(next.clientID)
                persistOutbox()
                continue
            }
            if outcome == .rejected || state == .failed {
                outboundQueue.removeAll { $0.clientID == next.clientID }
                failedOutbound[next.clientID] = next
                persistOutbox()
                continue
            }
            if case .notConnected = outcome {
                deliveries.queued(next.clientID)
                if !isConnectResetting,
                   status.connection == .online,
                   sendEpoch == connectionEpoch
                {
                    await resetStaleConnection()
                }
                persistOutbox()
                return
            }
            if case .transportError = outcome {
                deliveries.queued(next.clientID)
                if !isConnectResetting,
                   status.connection == .online,
                   sendEpoch == connectionEpoch
                {
                    await resetStaleConnection()
                }
                persistOutbox()
                return
            }
            // A send can finish after its stream was retired. Its result is
            // uncertain even if it reports that the old driver accepted it;
            // leave it queued for a fresh stream under the same client id.
            guard !isConnectResetting,
                  status.connection == .online,
                  sendEpoch == connectionEpoch
            else {
                deliveries.queued(next.clientID)
                persistOutbox()
                return
            }
            if case .sent = outcome {
                timelines.setLinkPreviewOnLocalEcho(of: next, preview: attempt.options.linkPreview?.preview)
                outboundQueue.removeAll { $0.clientID == next.clientID }
                rememberSent(next)
                persistOutbox()
            }
        }
    }

    var canFlushOutboundQueue: Bool {
        isSendReady
            && foregroundProbeTask == nil
            && !isConnectResetting
            && status.connection == .online
    }

    private func enqueue(_ message: OutboundMessage) {
        deliveries.queued(message.clientID)
        if !outboundQueue.contains(where: { $0.clientID == message.clientID }) {
            outboundQueue.append(message)
        }
        // Saved before the port sees it, so a kill mid-send loses nothing.
        persistOutbox()
    }

    /// Keeps every unconfirmed written message so disconnect replay and
    /// outbox persistence cannot drop one before an ack or server echo.
    private func rememberSent(_ message: OutboundMessage) {
        recentlyAcknowledgedOutbound[message.clientID] = nil
        sentOutbound[message.clientID] = message
        sentOrder.removeAll { $0 == message.clientID }
        sentOrder.append(message.clientID)
    }

    /// Moves a confirmed stanza out of the retry set but retains a bounded
    /// window for recipient bounces that follow stream acknowledgement.
    func sentMessageAcknowledged(_ clientID: String) {
        let message = sentOutbound.removeValue(forKey: clientID)
            ?? failedOutbound.removeValue(forKey: clientID)
            ?? outboundQueue.first { $0.clientID == clientID }
            ?? recentlyAcknowledgedOutbound[clientID]
        sentOrder.removeAll { $0 == clientID }
        failedOutbound[clientID] = nil
        outboundQueue.removeAll { $0.clientID == clientID }
        retryingOutboundIDs.remove(clientID)
        resetBeforeRetryIDs.remove(clientID)
        if let message {
            recentlyAcknowledgedOutbound[message.clientID] = message
        }
    }

    /// Correlate explicit errors without trusting their echoed body or metadata.
    func messageRejected(_ clientID: String, from: JID, to: JID?, reason: String? = nil) {
        guard to == nil || to?.bare == account.jid,
              let message = sentOutbound[clientID]
                ?? outboundQueue.first(where: { $0.clientID == clientID })
                ?? recentlyAcknowledgedOutbound[clientID]
                ?? failedOutbound[clientID]
        else { return }
        let recipient = message.conversation.jid
        // Only a service domain can report failures for another recipient.
        // Our bare account is a peer identity, including when the core uses
        // it as the RFC 6120 default for a missing `from`.
        let serviceError = from.resource == nil && from.bare.localpart == nil
            && (from.bare.domain == account.jid.domain || from.bare.domain == recipient.domain)
        // Native conversations target bare accounts or bare rooms. A room
        // occupant is a distinct entity and cannot reject a groupchat send.
        let recipientError = from.bare == recipient
            && (!message.conversation.isRoom || from.resource == nil)
        guard serviceError || recipientError else { return }
        sentMessageFailed(clientID, bounced: true, reason: reason)
    }

    /// The written message failed after all (XEP-0198 or an error bounce):
    /// make it retryable.
    func sentMessageFailed(_ clientID: String, bounced: Bool, reason: String? = nil) {
        let awaitingRetry = retryingOutboundIDs.contains(clientID)
            && outboundQueue.contains { $0.clientID == clientID }
        if awaitingRetry {
            if bounced {
                deliveries.bounced(clientID, reason: reason)
                if status.connection == .online, !isConnectResetting {
                    resetBeforeRetryIDs.insert(clientID)
                }
            }
            // A failure event from the previous attempt must not cancel an
            // explicit retry before that retry gets its own send attempt.
            persistOutbox()
            return
        }
        let message = sentOutbound.removeValue(forKey: clientID)
            ?? outboundQueue.first { $0.clientID == clientID }
            ?? recentlyAcknowledgedOutbound.removeValue(forKey: clientID)
            ?? failedOutbound[clientID]
        sentOrder.removeAll { $0 == clientID }
        if message != nil {
            outboundQueue.removeAll { $0.clientID == clientID }
        }
        if bounced {
            deliveries.bounced(clientID, reason: reason)
        } else {
            deliveries.failed(clientID)
        }
        if deliveries.state(of: clientID) == .failed, let message {
            failedOutbound[clientID] = message
        } else if deliveries.state(of: clientID) == .acknowledged, let message {
            failedOutbound[clientID] = nil
            recentlyAcknowledgedOutbound[message.clientID] = message
        }
        persistOutbox()
    }

    /// The optimistic row: our occupant JID in a room (so the reflection
    /// dedupes on the same sender), our bare JID in 1:1.
    func localEcho(of message: OutboundMessage) -> WireMessage {
        let conversation = message.conversation
        let from = ownJID(in: conversation)
        return WireMessage(
            type: conversation.isRoom ? .groupchat : .chat,
            from: from,
            to: JID(bare: conversation.jid, resource: nil),
            identity: MessageIdentity(messageID: message.clientID, originID: message.clientID),
            body: message.body,
            thread: message.options.thread?.id,
            parentThread: message.options.thread?.parent,
            reply: message.options.reply.map {
                WireMessage.ReplyTarget(id: $0.targetID, author: $0.author, fallback: $0.fallback)
            },
            markupSpans: message.options.markupSpans,
            references: message.options.references,
            isSticker: message.options.sticker != nil,
            stickerPack: message.options.sticker,
            sharedFiles: message.options.sharedFiles,
            authorRealJID: conversation.isRoom ? account.jid : nil
        )
    }

    func ownJID(in conversation: ConversationID) -> JID? {
        if conversation.isRoom {
            return conversation.jid.with(resource: account.nick)
        }
        return JID(bare: account.jid, resource: nil)
    }

    static func makeClientID() -> String {
        UUID().uuidString.lowercased()
    }

    // MARK: - Message actions

    /// Toggles our `emoji` reaction on `item` (XEP-0444 sends the full set).
    public func toggleReaction(_ emoji: String, on item: TimelineItem) async -> Bool {
        guard let target = item.actionTargetID, let from = ownJID(in: item.conversation) else { return false }
        var mine = item.reactions.filter(\.includesMine).map(\.emoji)
        if let index = mine.firstIndex(of: emoji) {
            mine.remove(at: index)
        } else {
            mine.append(emoji)
        }
        guard await port.sendReaction(to: target, emojis: mine, in: item.conversation) else { return false }
        // A room reflects the reaction back; only 1:1 needs a local apply.
        guard !item.conversation.isRoom else { return true }
        let senderKey = item.conversation.isRoom ? from.description : from.bare.description
        timelines.applyLocalMutation(
            .reaction(
                targetID: target, from: from, senderKey: senderKey, isMine: true, emojis: mine,
                senderName: names.displayName(of: account.jid)
            ),
            in: item.conversation
        )
        return true
    }

    /// XEP-0308 correction of one of our own messages. The correction
    /// re-sends the whole message, as the XEP requires: the draft's text
    /// and references (markup and ranges are recomputed against the new
    /// body) with the original's reply, thread and attachments; a
    /// sub-thread's parent is the original's, else the one known now. The
    /// draft's own reply, thread and attachments are ignored. A sticker is
    /// not text and cannot be corrected.
    public func edit(_ item: TimelineItem, draft: Draft, linkPreview: LinkPreviewPayload? = nil) async -> Bool {
        guard !isStopped,
              item.isMine,
              item.tombstone == nil,
              !item.message.isSticker,
              let target = item.correctionTargetID,
              let from = ownJID(in: item.conversation),
              let composed = MessageComposer.compose(correctionDraft(of: item, draft: draft))
        else { return false }
        var options = composed.options
        options.mentionDirectory = mentionDirectory(for: item.conversation)
        if let thread = item.message.thread {
            options.thread = ThreadTarget(
                id: thread,
                parent: item.message.parentThread ?? threadParent(of: thread, in: item.conversation)
            )
        }
        options.linkPreview = linkPreview?.ifFresh(at: now())
        let outcome = await port.sendCorrection(of: target, body: composed.body, in: item.conversation, options: options)
        guard case let .sent(originID) = outcome else { return false }
        let content = CorrectedContent(body: composed.body, options: options, linkPreviews: options.linkPreview.map { [$0.preview] } ?? [])
        // A room reflects the correction, and may reject it (for example
        // after a reconnect changed our occupancy); apply only in 1:1.
        if item.conversation.isRoom {
            recordRoomMediaCorrection(originID, targetID: target, replacing: item, content: content)
            return true
        }
        timelines.applyLocalMutation(
            .correction(targetID: target, from: from, content: content),
            in: item.conversation
        )
        return true
    }

    /// The mention directory for typed `@name` tokens, each target with
    /// its display name: in a room its occupants, in 1:1 the peer, then
    /// the directory users the conversation's `@` searches found.
    func mentionDirectory(for conversation: ConversationID) -> MentionDirectory? {
        let jid = conversation.jid
        guard conversation.isRoom else {
            return .direct(
                peer: jid, directoryUsers: mentionSearches.seenUsers(in: jid), ownJID: account.jid,
                displayName: { names.displayName(of: $0) }
            )
        }
        let occupants = Array(presence.occupants(in: jid).values)
        return .room(
            occupants: occupants,
            ownNick: presence.selfNicks[jid],
            directoryUsers: mentionSearches.seenUsers(in: jid),
            ownJID: account.jid,
            displayName: { names.displayName(of: $0) }
        )
    }

    private func correctionDraft(of item: TimelineItem, draft: Draft) -> Draft {
        let timeline = timelines.timeline(for: item.conversation)
        let reply = item.message.reply.flatMap { target -> ReplyContext? in
            guard let author = target.author else { return nil }
            let parent = timeline.item(withID: target.id)
            return ReplyContext(
                targetID: target.id,
                author: author,
                parentBody: parent?.body ?? "",
                parentAuthorName: parent.map { names.authorName(of: $0) } ?? ""
            )
        }
        return Draft(
            text: draft.text,
            references: draft.references,
            reply: reply,
            thread: item.message.thread,
            attachments: item.message.sharedFiles
        )
    }

    /// XEP-0424 retraction of one of our own messages. A room may reject
    /// it, so rooms wait for the reflected retraction.
    public func retract(_ item: TimelineItem) async -> Bool {
        guard item.isMine, let target = item.retractionTargetID, let from = ownJID(in: item.conversation) else { return false }
        guard await port.sendRetraction(of: target, in: item.conversation) else { return false }
        guard !item.conversation.isRoom else { return true }
        timelines.applyLocalMutation(.retraction(targetID: target, from: from), in: item.conversation)
        return true
    }

    /// XEP-0425 moderation of any message in a room we moderate. The room
    /// broadcasts the tombstone, so nothing is applied locally.
    public func moderate(_ item: TimelineItem, reason: String?) async -> Bool {
        guard item.conversation.isRoom, let target = item.actionTargetID else { return false }
        return await port.sendModeration(of: target, in: item.conversation.jid, reason: reason)
    }

    /// Whether we may moderate others' messages in `room`.
    public func canModerate(in conversation: ConversationID) -> Bool {
        guard conversation.isRoom else { return false }
        return selfOccupant(in: conversation.jid)?.canModerate == true
    }

    /// XEP-0045 §7.5: a visitor has no voice, so a moderated room refuses
    /// its messages. Unknown (not yet joined) is not "no voice".
    public func hasNoVoice(in conversation: ConversationID) -> Bool {
        guard conversation.isRoom else { return false }
        return selfOccupant(in: conversation.jid)?.role == .visitor
    }

    // MARK: - Typing (XEP-0085)

    /// Call on every composer edit. Sends `composing` once, then `paused`
    /// after a quiet period.
    public func userTyped(in conversation: ConversationID) {
        noteActivity()
        guard connection == .online, sendsChatStates else { return }
        if sentChatStates[conversation] != .composing {
            sentChatStates[conversation] = .composing
            let port = self.port
            Task { _ = await port.sendChatState(.composing, in: conversation) }
        }
        typingPauseTasks[conversation]?.cancel()
        typingPauseTasks[conversation] = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            guard !Task.isCancelled, let self else { return }
            self.typingPauseTasks[conversation] = nil
            guard self.sendsChatStates, self.sentChatStates[conversation] == .composing else { return }
            self.sentChatStates[conversation] = .paused
            _ = await self.port.sendChatState(.paused, in: conversation)
        }
    }

    /// Ends our composing state without a message (draft cleared, screen
    /// left). A sent message ends it implicitly.
    public func stopTyping(in conversation: ConversationID, notify: Bool = false) {
        typingPauseTasks[conversation]?.cancel()
        typingPauseTasks[conversation] = nil
        let wasComposing = sentChatStates[conversation] == .composing
        sentChatStates[conversation] = nil
        if notify, wasComposing, sendsChatStates, connection == .online {
            let port = self.port
            Task { _ = await port.sendChatState(.active, in: conversation) }
        }
    }
}

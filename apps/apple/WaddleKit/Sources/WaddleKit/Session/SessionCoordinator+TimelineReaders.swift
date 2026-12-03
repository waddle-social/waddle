extension SessionCoordinator {
    /// Retains loaded rows for a screen, including while another conversation is being read.
    public func retainTimeline(of conversation: ConversationID, for screen: ConversationScreenID) {
        timelineReaders[conversation, default: []].insert(screen)
    }

    /// Lets future live inserts trim if this was the last reader.
    public func releaseTimeline(of conversation: ConversationID, for screen: ConversationScreenID) {
        timelineReaders[conversation]?.remove(screen)
        if timelineReaders[conversation]?.isEmpty == true {
            timelineReaders.removeValue(forKey: conversation)
        }
    }
}

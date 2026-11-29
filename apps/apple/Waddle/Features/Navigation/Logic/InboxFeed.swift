import Foundation
import WaddleKit

/// VoiceOver copy for Inbox rows.
enum InboxCopy {
    static func groupLabel(_ group: UnreadOverviewGroup) -> String {
        var parts = [group.title]
        if group.unread > 0 {
            parts.append(group.unread == 1 ? "1 unread" : "\(group.unread) unread")
        }
        if group.mentionsMe {
            parts.append("mentions you")
        }
        let threads = group.threads.count
        if threads > 0 {
            parts.append(threads == 1 ? "1 thread with replies" : "\(threads) threads with replies")
        }
        return parts.joined(separator: ", ")
    }

    static func threadLabel(_ thread: UnreadOverviewThread) -> String {
        let replies = thread.unread == 1 ? "1 unread reply" : "\(thread.unread) unread replies"
        return "Thread \(thread.title), \(replies)"
    }
}

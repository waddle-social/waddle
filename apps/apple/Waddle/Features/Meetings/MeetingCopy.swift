import Foundation
import WaddleKit

/// What the meeting sheet says about a meeting, in the web's words.
struct MeetingCopy {
    var kicker: String?
    var body: String?
    var isLive = false
    /// Where it is and what it is about, while that still matters.
    var showsDetails = false

    init(_ state: MeetingState, at now: Date, calendar: Calendar, offersCall: Bool = true) {
        func countdown(_ date: EventOccurrence) -> String {
            let zone = calendar.timeZone
            return MeetingState.countdown(to: date.start.date(in: zone), at: now, timeZone: zone)
        }
        switch state {
        case .loading, .unavailable, .notFound:
            break
        case .noRoom:
            body = "This event has no room to meet in. The organiser can add one."
        case let .upcoming(_, date):
            kicker = countdown(date)
            body = "You can join from 15 minutes before it starts. This screen updates on its own."
            showsDetails = true
        case let .open(_, date, hasStarted):
            kicker = hasStarted ? "Happening now" : countdown(date)
            isLive = hasStarted
            body = offersCall ? nil : MeetingProblem.noCalls.message
            showsDetails = true
        case let .ended(_, date):
            kicker = "Ended"
            body = date == nil ? "This meeting has no dates left." : "This meeting has ended."
        case .archived:
            kicker = "Archived"
            body = "This meeting is over. This room is archived. You can read it, but nothing new can be added."
        }
    }

    /// What VoiceOver says when the meeting moves on by itself.
    static func announcement(from old: MeetingState, to new: MeetingState) -> String? {
        switch (old, new) {
        case (.upcoming, .open(_, _, hasStarted: false)): "The meeting is open. You can join now."
        case (.upcoming, .open(_, _, hasStarted: true)), (.open(_, _, hasStarted: false), .open(_, _, hasStarted: true)):
            "The meeting has started."
        case (.open, .ended), (.open, .upcoming), (.upcoming, .archived), (.open, .archived): "The meeting has ended."
        case (.upcoming, .notFound), (.open, .notFound): "The meeting was cancelled."
        default: nil
        }
    }
}

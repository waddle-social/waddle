import Foundation

struct HomeGreeting {
    private enum TimeOfDay {
        case morning, afternoon, evening, night

        var greeting: String {
            switch self {
            case .morning: "Good morning"
            case .afternoon: "Good afternoon"
            case .evening: "Good evening"
            case .night: "Late one tonight"
            }
        }

        var quietMessage: String {
            switch self {
            case .morning: "Everything's quiet. A good moment to start something."
            case .afternoon: "All caught up. The room is yours."
            case .evening: "All caught up. Maybe say hi to someone."
            case .night: "Quiet night. Sleep well — or send a long-form note."
            }
        }
    }

    let title: String
    private let date: String
    private let timeOfDay: TimeOfDay

    init(now: Date, timeZone: TimeZone, locale: Locale, name: String) {
        let calendar = CalendarDay.gregorian(timeZone)
        timeOfDay = switch calendar.component(.hour, from: now) {
        case 5..<11: .morning
        case 11..<17: .afternoon
        case 17..<22: .evening
        default: .night
        }
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        title = name.isEmpty ? "\(timeOfDay.greeting)." : "\(timeOfDay.greeting), \(name)."
        let style = Date.FormatStyle(locale: locale, calendar: calendar, timeZone: timeZone)
        date = now.formatted(style.weekday(.abbreviated).month(.abbreviated).day())
    }

    func kicker(around: Int, inHuddle: Int) -> String {
        ([date] + [
            around > 0 ? "\(around) around" : nil,
            inHuddle > 0 ? "\(inHuddle) in a huddle" : nil,
        ].compactMap { $0 }).joined(separator: " · ")
    }

    func summary(for parts: [String]) -> String {
        parts.isEmpty ? timeOfDay.quietMessage : parts.joined(separator: " · ")
    }

    static func summaryParts(mentions: Int, unread: Int, replies: Int, calls: Int, friends: Int) -> [String] {
        [
            Self.count(mentions, "mention", "mentions"),
            Self.count(unread, "unread message", "unread messages"),
            Self.count(replies, "thread reply", "thread replies"),
            Self.count(calls, "active call", "active calls"),
            Self.count(friends, "friend online", "friends online"),
        ].compactMap { $0 }
    }

    static func count(_ value: Int, _ singular: String, _ plural: String) -> String? {
        guard value > 0 else { return nil }
        return "\(value) \(value == 1 ? singular : plural)"
    }
}

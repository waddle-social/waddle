import Foundation

public enum PlanningCalendar {
    public enum ExportError: Error, Equatable {
        case noScheduledItems
    }

    public static func text(items: [PlanningItem], room: BareJID, now: Date = Date()) throws -> String {
        let format = Date.ISO8601FormatStyle(dateSeparator: .omitted, timeSeparator: .omitted)
        let stamp = format.format(now)
        var lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Waddle//Event Planning//EN", "CALSCALE:GREGORIAN"]
        for item in items where item.kind == .event || item.kind == .itinerary {
            guard let start = item.startsAt else { continue }
            lines += [
                "BEGIN:VEVENT",
                "UID:\(escape("\(item.id)@\(room)"))",
                "DTSTAMP:\(stamp)",
                "DTSTART:\(format.format(start))",
                "SUMMARY:\(escape(item.title))",
            ]
            if let end = item.endsAt { lines.append("DTEND:\(format.format(end))") }
            if let description = item.description, !description.isEmpty {
                lines.append("DESCRIPTION:\(escape(description))")
            }
            if let location = item.location, !location.isEmpty { lines.append("LOCATION:\(escape(location))") }
            if item.status == .cancelled { lines.append("STATUS:CANCELLED") }
            lines.append("END:VEVENT")
        }
        guard lines.last == "END:VEVENT" else { throw ExportError.noScheduledItems }
        lines.append("END:VCALENDAR")
        return lines.map(fold).joined(separator: "\r\n") + "\r\n"
    }

    private static func escape(_ text: String) -> String {
        text.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: ";", with: "\\;")
            .replacingOccurrences(of: ",", with: "\\,")
    }

    private static func fold(_ line: String) -> String {
        var folded = ""
        var bytes = 0
        for scalar in line.unicodeScalars {
            let count = scalar.utf8.count
            if bytes + count > 75 {
                folded += "\r\n "
                bytes = 1
            }
            folded.unicodeScalars.append(scalar)
            bytes += count
        }
        return folded
    }
}

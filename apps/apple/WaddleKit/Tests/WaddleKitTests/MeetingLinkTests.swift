import Foundation
import Testing

@testable import WaddleKit

struct MeetingLinkTests {
    @Test(arguments: [
        ("https://waddle.chat/meet/abc-123", "abc-123"),
        ("https://waddle.chat/meet/abc-123/", "abc-123"),
        ("HTTPS://Waddle.Chat/meet/abc-123", "abc-123"),
        ("https://waddle.chat/meet/a%2Fb%20c%25", "a/b c%"),
        ("https://waddle.chat/meet/m%C3%B8te", "møte"),
        // The web's address bar names the account the tab shows.
        ("https://waddle.chat/a/0123456789abcdef/meet/abc-123", "abc-123"),
        // A mail client's tracking does not make it another meeting.
        ("https://waddle.chat/meet/abc-123?utm_source=mail#top", "abc-123"),
    ])
    func namesTheEvent(_ link: String, _ eventID: String) {
        #expect(URL(string: link).flatMap(MeetingLink.init(url:))?.eventID == eventID)
    }

    @Test(arguments: [
        "http://waddle.chat/meet/abc",
        "waddle://waddle.chat/meet/abc",
        "https://waddle.chat.example.com/meet/abc",
        "https://www.waddle.chat/meet/abc",
        "https://waddle.social/meet/abc",
        "https://waddle.chat:8443/meet/abc",
        "https://someone@waddle.chat/meet/abc",
        "https://waddle.chat/",
        "https://waddle.chat/meet",
        "https://waddle.chat/meet/",
        "https://waddle.chat/meet/abc/edit",
        "https://waddle.chat/Meet/abc",
        "https://waddle.chat/events/abc",
        "https://waddle.chat/a/not-a-key/meet/abc",
        "https://waddle.chat/meet/%FF",
        "https://waddle.chat/meet/%20",
    ])
    func ignoresEverythingElse(_ link: String) throws {
        #expect(MeetingLink(url: try #require(URL(string: link))) == nil)
    }
}

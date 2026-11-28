import Foundation
import Observation

/// How people are named on screen. The identity provider names each
/// account; the server stamps that name (XEP-0172) on the messages it
/// routes and archives and on room presence, and the shared core
/// remembers it per bare JID. People are shown by that display name and
/// identified by JID: a name never decides who someone is. Without one,
/// a person is shown by their localpart.
public enum DisplayNames {
    /// The name trimmed, or nil when nothing is left.
    public static func clean(_ name: String?) -> String? {
        guard let trimmed = name?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else { return nil }
        return trimmed
    }

    /// What shows for an account with no display name: its localpart, or
    /// the domain of an address without one.
    public static func fallback(_ jid: BareJID) -> String {
        jid.localpart ?? jid.domain
    }
}

/// The one place the apps resolve a person's display name: what the
/// shared core learned for a bare JID (`lookup`), else a name this
/// session saw stamped on a message, presence or directory result, else
/// the localpart. Names seen are recorded here so views that show them
/// update when one arrives; the core's own record survives reconnects.
@MainActor
@Observable
public final class DisplayNameStore {
    /// Names this session saw, by bare JID.
    public private(set) var seen: [BareJID: String] = [:]
    /// The shared core's display-name lookup.
    @ObservationIgnored var lookup: @MainActor (BareJID) -> String?

    public init(lookup: @escaping @MainActor (BareJID) -> String? = { _ in nil }) {
        self.lookup = lookup
    }

    /// The display name known for `jid`, nil when none is.
    public func displayName(of jid: BareJID) -> String? {
        // Read first so a view that asks is redrawn when a name arrives.
        let recorded = seen[jid]
        return DisplayNames.clean(lookup(jid)) ?? recorded
    }

    /// How to show `jid`: its display name, else its localpart.
    public func name(of jid: BareJID) -> String {
        displayName(of: jid) ?? DisplayNames.fallback(jid)
    }

    /// How to show a room occupant: the name its presence carries, else
    /// the one known for its real JID, else its nick.
    public func name(of occupant: Occupant) -> String {
        occupant.displayName ?? occupant.realJID.flatMap(displayName(of:)) ?? occupant.nick
    }

    /// How to show someone in a room known by their real JID when there is
    /// one: its display name, else their nick, else its localpart.
    public func name(of jid: BareJID?, nick: String) -> String {
        if let jid, let name = displayName(of: jid) { return name }
        if !nick.isEmpty { return nick }
        return jid.map(DisplayNames.fallback) ?? ""
    }

    /// How to show a row's author: the name stamped on the message, else
    /// the one known for the author's real JID, else the row's own label
    /// (room nick, or localpart in 1:1).
    public func authorName(of item: TimelineItem) -> String {
        item.message.senderDisplayName ?? item.authorJID.flatMap(displayName(of:)) ?? item.authorName
    }

    /// Records a name seen for `jid`. A blank one records nothing.
    public func record(_ name: String?, for jid: BareJID?) {
        guard let jid, let name = DisplayNames.clean(name), seen[jid] != name else { return }
        seen[jid] = name
    }

    public func clear() {
        seen.removeAll()
    }
}

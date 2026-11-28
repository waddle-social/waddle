import Foundation

/// Decides how a XEP-0372 reference is highlighted for the signed-in
/// account: the same rule the coordinator uses for mention alerts.
/// Room-wide `@everyone` / `@here` are XEP-0513 spans, not references.
enum MentionHighlight {
    static func kind(of reference: Reference, account: AccountIdentity, in conversation: ConversationID) -> RichMentionKind? {
        guard reference.kind == .mention else { return nil }
        guard let jid = reference.mentionedJID else { return .someone }
        // A mention identifies a person by bare JID, as the server decides
        // it; our nick in the room is the room's address, not us.
        return jid.bare == account.jid ? .me : .someone
    }
}

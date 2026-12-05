import Foundation
import Observation
import WaddleKit

/// A signed-in session: the account, its coordinator and navigation.
@MainActor
@Observable
final class ActiveSession {
    let auth: AuthSession
    let account: Account
    /// Where this account searches GIFs: its tenant's web app, else its server.
    let gifProxyOrigin: URL
    let coordinator: SessionCoordinator
    let navigation = NavigationModel()
    /// The media of this session's call; the call dock reads and drives it.
    let callMedia: LiveKitCallMediaController
    /// What the person chose on the stage of this session's call.
    let callStage: CallStageModel
    #if os(macOS)
    /// The window this session's call floats in while it is in Picture-in-Picture.
    let callFloating: CallFloatingWindow
    #endif

    /// Whose push registrations this session makes and answers.
    var pushOwner: PushRegistrationStore.Owner {
        PushRegistrationStore.Owner(server: account.origin, account: account.jid)
    }

    /// The bare JID a session is for.
    static func jid(of auth: AuthSession) -> BareJID? {
        BareJID(parsing: auth.jid) ?? JID(parsing: auth.jid)?.bare
    }

    init?(auth: AuthSession, account: Account, preferences: Preferences) {
        guard Self.jid(of: auth) == account.jid,
              let webSocket = AuthClient.xmppWebSocketURL(auth.xmppWebsocketURL, server: account.origin)
        else { return nil }
        let jid = account.jid
        let identity = AccountIdentity(jid: jid, nick: auth.username, resource: ServerSettings.resource)
        let config = WaddleConfig(
            serverUrl: webSocket.absoluteString,
            jid: jid.description,
            accessToken: auth.sessionID,
            resource: ServerSettings.resource,
            // The FFI never hands resume state back, so this app never
            // resumes. Asking the server to park the session would only make
            // it count messages as delivered to a stream nobody resumes and
            // skip the push for them.
            resumable: false
        )
        let outbox: any OutboxStore
        if let file = FileOutboxStore.applicationSupport(for: account) {
            outbox = file
        } else {
            outbox = InMemoryOutboxStore()
        }
        let callMedia = LiveKitCallMediaController()
        self.auth = auth
        self.account = account
        self.gifProxyOrigin = GifSearchRequest.proxyOrigin(advertised: auth.gifProxyOrigin, server: account.origin)
        self.callMedia = callMedia
        self.coordinator = SessionCoordinator(
            account: identity,
            port: FFIXmppPort(
                config: config, linkPreviewMediaOrigin: auth.linkPreviewMediaOrigin,
                followedSpaces: FileFollowedSpaceStorage.applicationSupport(for: account.key)),
            outboxStore: outbox,
            handlesCalls: true, callMedia: callMedia
        )
        coordinator.sendsReadReceipts = preferences.sendsReadReceipts
        coordinator.sendsChatStates = preferences.sendsChatStates
        callStage = CallStageModel(calls: coordinator.calls, media: callMedia)
        #if os(macOS)
        callFloating = CallFloatingWindow(session: coordinator, stage: callStage, media: callMedia)
        #endif
    }
}

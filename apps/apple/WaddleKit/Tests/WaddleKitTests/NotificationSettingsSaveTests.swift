import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct NotificationSettingsSaveTests {
    @Test func roomModeFailureKeepsTheOldModeAndExplainsTheAdminFix() async {
        let port = FakePort()
        port.notifySettingsWriteResult = .failure(.notificationSettingsStorageMismatch)
        let session = SessionCoordinator(account: me, port: port)
        let save = NotificationSettingsSave()

        await save.perform(for: roomConversation) {
            try await session.setNotifyMode(.never, for: roomConversation)
        }

        #expect(session.directory.notifyMode(for: roomConversation) == .onMention)
        #expect(save.errorMessage == "This room's notification settings were saved by an older version of Waddle. Ask a server admin to reset them.")
    }

    @Test func directPreviewFailureUsesPersonalCopyAndCanBeRetried() async {
        let port = FakePort()
        port.notifySettingsWriteResults = [.failure(.notificationSettingsStorageMismatch), .success(())]
        let session = SessionCoordinator(account: me, port: port)
        let conversation = ConversationID.direct(bare("bob@waddle.test"))
        let save = NotificationSettingsSave()

        await save.perform(for: conversation) {
            try await session.setShowsMessagesInPush(true, for: conversation)
        }
        #expect(!session.directory.showsMessagesInPush(for: conversation))
        #expect(save.errorMessage == "Your direct-message notification settings were saved by an older version of Waddle, so they couldn't be saved. Ask a server admin to reset them.")

        await save.perform(for: conversation) {
            #expect(save.errorMessage == nil)
            try await session.setShowsMessagesInPush(true, for: conversation)
        }
        #expect(session.directory.showsMessagesInPush(for: conversation))
        #expect(save.errorMessage == nil)
    }

    @Test(arguments: [
        (PortError.notConnected, "You're offline. Try again when you're connected."),
        (PortError.timeout, "The server took too long to answer. Try again."),
        (PortError.rejected, "The server declined this request."),
        (PortError.invalidRequest, "That doesn't look right. Check it and try again."),
        (PortError.failed, "Couldn't save the setting. Try again in a moment."),
    ])
    func portFailuresKeepTheirActionCopy(error: PortError, message: String) async {
        let save = NotificationSettingsSave()

        await save.perform(for: roomConversation) { throw error }

        #expect(save.errorMessage == message)
    }

    @Test func unexpectedFailuresUseTheWebRetryMessage() async {
        struct UnexpectedFailure: Error {}
        let save = NotificationSettingsSave()

        await save.perform(for: roomConversation) { throw UnexpectedFailure() }

        #expect(save.errorMessage == "Couldn't save the setting. Try again in a moment.")
    }

    @Test func aSaveBlocksAnotherChangeUntilItSettles() async {
        let save = NotificationSettingsSave()

        await save.perform(for: roomConversation) {
            #expect(save.isSaving)
            await save.perform(for: roomConversation) {
                Issue.record("A second change should wait for the current save to finish")
            }
            #expect(save.isSaving)
        }

        #expect(!save.isSaving)
    }

    @Test func aFailedMuteKeepsThePreviousModeAndItsErrorCanBeDismissed() async {
        let port = FakePort()
        port.notifySettingsWriteResult = .failure(.timeout)
        let session = SessionCoordinator(account: me, port: port)
        let previous = session.directory.notifyMode(for: roomConversation)
        let save = NotificationSettingsSave()

        await save.perform(for: roomConversation) {
            try await session.toggleNotifyMute(for: roomConversation)
        }

        #expect(session.directory.notifyMode(for: roomConversation) == previous)
        #expect(save.errorMessage == "The server took too long to answer. Try again.")

        save.dismissError()
        #expect(save.errorMessage == nil)
    }
}

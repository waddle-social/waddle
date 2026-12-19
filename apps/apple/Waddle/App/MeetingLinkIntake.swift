import SwiftUI
import WaddleKit

extension AppState {
    /// Takes a meeting link, to be shown once an account is signed in and
    /// on screen. False for any other address.
    @discardableResult
    func openMeeting(at url: URL) -> Bool {
        guard let link = MeetingLink(url: url) else { return false }
        openedMeeting = link
        return true
    }

    /// The link to show now. Signing in to one more account covers the
    /// shell, and may be what the link was waiting for.
    private var meetingToShow: MeetingLink? {
        isSigningInOverShell ? nil : openedMeeting
    }

    fileprivate struct Presentation: ViewModifier {
        let app: AppState
        let navigation: NavigationModel

        func body(content: Content) -> some View {
            content.onChange(of: app.meetingToShow, initial: true) { _, link in
                guard let link else { return }
                app.openedMeeting = nil
                navigation.sheet = .meeting(link)
            }
        }
    }
}

extension View {
    /// Receives the meeting links the system hands the app, and those
    /// followed inside it, which would otherwise open in a browser.
    func receivingMeetingLinks(_ app: AppState) -> some View {
        onOpenURL { app.openMeeting(at: $0) }
            .onContinueUserActivity(NSUserActivityTypeBrowsingWeb) { activity in
                if let url = activity.webpageURL { app.openMeeting(at: url) }
            }
            .environment(\.openURL, OpenURLAction { app.openMeeting(at: $0) ? .handled : .systemAction })
            #if os(macOS)
            // In the window that is there, not in a new one.
            .handlesExternalEvents(preferring: ["*"], allowing: ["*"])
            #endif
    }

    /// Shows a received link in the shown account's shell.
    func showingMeetingLinks(_ app: AppState, navigation: NavigationModel) -> some View {
        modifier(AppState.Presentation(app: app, navigation: navigation))
    }
}

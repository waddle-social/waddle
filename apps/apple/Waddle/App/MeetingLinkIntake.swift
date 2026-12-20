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

    /// The shell shows one sheet at a time, and the one that is open may
    /// hold something typed: a link waits until it is closed.
    fileprivate struct Presentation: ViewModifier {
        let app: AppState
        let navigation: NavigationModel

        func body(content: Content) -> some View {
            content
                .task(id: app.meetingToShow) {
                    guard let link = app.meetingToShow else { return }
                    while AppState.meetingLinkWaits(behind: navigation.sheet, and: ShellCover.open) {
                        // The Mac tells when a sheet has closed
                        // (`didEndSheetNotification`), iOS does not: both
                        // are asked, so there is one way to get it right.
                        try? await Task.sleep(for: .milliseconds(200))
                        if Task.isCancelled { return }
                    }
                    app.openedMeeting = nil
                    navigation.sheet = .meeting(link)
                }
        }
    }

    /// Whether a link has to wait for what is open: `sheet` is the shell's
    /// own, and `covers` is everything over any of the app's windows.
    static func meetingLinkWaits(behind sheet: SheetRoute?, and covers: [ShellCover]) -> Bool {
        // Another meeting on show holds nothing to lose.
        if case .meeting = sheet { return false }
        return sheet != nil || covers.contains(.sheet)
    }
}

/// Something presented over a window of the app, by whichever screen.
enum ShellCover {
    case sheet
    /// A phone's call, which makes way for the shell's sheets by itself
    /// (`CallCover`).
    case call

    /// Over all of the app's windows, as they share the shell's sheet.
    @MainActor static var open: [ShellCover] {
        #if os(macOS)
        // A closed window stays listed, with the sheet it was closed with.
        NSApp.windows.filter { ($0.isVisible || $0.isMiniaturized) && $0.attachedSheet != nil }.map { _ in .sheet }
        #else
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }.flatMap(\.windows).compactMap(\.rootViewController)
            .flatMap { (root: UIViewController) in
                sequence(first: root, next: \.presentedViewController).dropFirst()
            }
            .map { CallCoverMark.isIn($0.view) ? .call : .sheet }
        #endif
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

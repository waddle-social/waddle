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
        @State private var window = ShellWindow()

        func body(content: Content) -> some View {
            content
                .background(ShellWindow.Reader(window: window))
                .task(id: app.meetingToShow) {
                    guard let link = app.meetingToShow else { return }
                    while isCovered {
                        // Neither system tells when any sheet has closed.
                        try? await Task.sleep(for: .milliseconds(200))
                        if Task.isCancelled { return }
                    }
                    app.openedMeeting = nil
                    navigation.sheet = .meeting(link)
                }
        }

        private var isCovered: Bool {
            // Another meeting on show holds nothing to lose.
            if case .meeting = navigation.sheet { return false }
            return navigation.sheet != nil || window.hasSheet
        }
    }
}

/// The window a view is in, and whether something is presented over it,
/// whichever screen presented it.
@MainActor
private final class ShellWindow {
    #if os(macOS)
    private weak var view: NSView?
    var hasSheet: Bool { view?.window?.attachedSheet != nil }

    struct Reader: NSViewRepresentable {
        let window: ShellWindow

        func makeNSView(context: Context) -> NSView {
            let view = NSView()
            window.view = view
            return view
        }

        func updateNSView(_ view: NSView, context: Context) { window.view = view }
    }
    #else
    private weak var view: UIView?
    var hasSheet: Bool { view?.window?.rootViewController?.presentedViewController != nil }

    struct Reader: UIViewRepresentable {
        let window: ShellWindow

        func makeUIView(context: Context) -> UIView {
            let view = UIView()
            view.isUserInteractionEnabled = false
            window.view = view
            return view
        }

        func updateUIView(_ view: UIView, context: Context) { window.view = view }
    }
    #endif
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

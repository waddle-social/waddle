import SwiftUI
import WaddleKit

/// Picks the attachment's inline controls and keeps playback scoped to its row.
struct InlineMediaPlayer: View {
    enum Medium { case audio, video }

    @Environment(SessionCoordinator.self) private var session
    @State private var playback = InlineMediaPlayback()
    let file: SharedFile
    let medium: Medium

    var body: some View {
        let player = playback.player
        Group {
            switch medium {
            case .audio:
                AttachmentAudioPlayer(file: file, playback: playback, togglePlayback: togglePlayback)
            case .video:
                AttachmentVideoPlayer(file: file, playback: playback, togglePlayback: togglePlayback)
            }
        }
        .task(id: player) {
            if let player { await playback.observe(player) }
        }
        .modifier(MessagePlaybackLifetime(hasPlayer: player != nil) { playback.stop() })
        .onChange(of: session.calls.state) { _, call in
            playback.updateCall(call)
        }
    }

    private func togglePlayback() {
        playback.togglePlayback(url: file.inlineMediaURL) { [session] in session.calls.state }
    }
}

/// A live row stays mounted even when it scrolls away. Measure only an
/// attached player, keeping the controls' identity stable when it starts.
struct MessagePlaybackLifetime: ViewModifier {
    @Environment(\.messageMediaLoading) private var loading
    let hasPlayer: Bool
    let stop: () -> Void

    func body(content: Content) -> some View {
        content
            .onDisappear(perform: stop)
            .background {
                if hasPlayer, loading == .liveTimeline {
                    Color.clear.onGeometryChange(for: Bool.self) { geometry in
                        let space = NamedCoordinateSpace.scrollView(axis: .vertical)
                        let frame = geometry.frame(in: space)
                        guard !frame.isEmpty else { return true }
                        return MessageMediaVisibility.allowsLoad(
                            frame: frame, viewportSize: geometry.bounds(of: space)?.size
                        )
                    } action: { visible in
                        if !visible { stop() }
                    }
                }
            }
    }
}

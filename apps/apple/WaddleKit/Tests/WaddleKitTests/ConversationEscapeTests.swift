import Testing
import WaddleKit

struct ConversationEscapeTests {
    @Test func aPresentationHasPriorityOverMessageInteractionAndTheInspector() {
        let target = ConversationEscape.target(
            hasPresentation: true, isReacting: true, hasMessageFocus: true, hasInspector: true
        )
        #expect(target == .presentation)
    }

    @Test func escapeStepsThroughReactionModeMessageFocusAndInspector() {
        #expect(ConversationEscape.target(
            hasPresentation: false, isReacting: true, hasMessageFocus: true, hasInspector: true
        ) == .reactionMode)
        #expect(ConversationEscape.target(
            hasPresentation: false, isReacting: false, hasMessageFocus: true, hasInspector: true
        ) == .messageFocus)
        #expect(ConversationEscape.target(
            hasPresentation: false, isReacting: false, hasMessageFocus: false, hasInspector: true
        ) == .inspector)
        #expect(ConversationEscape.target(
            hasPresentation: false, isReacting: false, hasMessageFocus: false, hasInspector: false
        ) == nil)
    }
}

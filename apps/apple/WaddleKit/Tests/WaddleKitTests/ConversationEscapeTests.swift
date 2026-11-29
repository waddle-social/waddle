import Testing
import WaddleKit

struct ConversationEscapeTests {
    @Test func aPresentationHasPriorityOverTheInspector() {
        #expect(ConversationEscape.target(hasPresentation: true, hasInspector: true) == .presentation)
        #expect(ConversationEscape.target(hasPresentation: true, hasInspector: false) == .presentation)
    }

    @Test func escapeTargetsAnOpenInspectorWithoutAPresentation() {
        #expect(ConversationEscape.target(hasPresentation: false, hasInspector: true) == .inspector)
        #expect(ConversationEscape.target(hasPresentation: false, hasInspector: false) == nil)
    }

    @Test func escapePopsAChildOfDetailsBeforeClosingTheInspector() {
        #expect(ConversationEscape.inspectorDismissal(hasInspector: true, hasDetailsDestination: true) == .detailsDestination)
        #expect(ConversationEscape.inspectorDismissal(hasInspector: true, hasDetailsDestination: false) == .route)
        #expect(ConversationEscape.inspectorDismissal(hasInspector: false, hasDetailsDestination: false) == nil)
    }
}

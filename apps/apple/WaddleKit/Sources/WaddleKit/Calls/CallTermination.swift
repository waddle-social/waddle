extension CallStore {
    func hangUpForTermination() async {
        // A glare winner can take the slot before the termination task runs.
        guard hasCallToHangUpForTermination else { return }
        // Nothing can be owed to a next stream: the app is quitting. The
        // one being opened, if any, has settled by now and takes it all.
        isStreamLost = false
        await hangUp()
    }

    var hasCallToHangUpForTermination: Bool {
        // Another device can still answer a call that only rang here.
        if case .incoming(let call) = state { return call.isAccepting }
        return state.isLive
    }
}

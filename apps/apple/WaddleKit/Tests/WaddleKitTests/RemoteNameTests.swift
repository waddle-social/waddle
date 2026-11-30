import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

private let ann = bare("ann@remote.example")
private let domain = "waddle.test"

/// A clock the tests move by hand.
private final class ManualClock: @unchecked Sendable {
    var current = Date(timeIntervalSince1970: 1_000_000)
    func advance(_ seconds: TimeInterval) { current = current.addingTimeInterval(seconds) }
}

private func makePolicy(_ clock: ManualClock, isRoom: @escaping (BareJID) -> Bool = { _ in false }) -> RemoteNamePolicy {
    RemoteNamePolicy(accountDomain: domain, isRoom: isRoom, now: { clock.current })
}

/// Federated people: who is remote, what the marker says, and when a
/// profile lookup for a missing name is allowed.
@MainActor
@Suite("Remote names")
struct RemoteNameTests {
    // MARK: - The marker

    @Test func aPersonOnAnotherDomainIsRemote() {
        let marker = RemoteUser.marker(for: ann, accountDomain: "Waddle.Test")
        #expect(marker == RemoteMarker(jid: ann, domain: "remote.example"))
        #expect(marker?.detail == "ann@remote.example\nHome server: remote.example")
        #expect(marker?.accessibilityValue == "ann@remote.example, home server remote.example")
        #expect(RemoteMarker.accessibilityLabel == "Remote user")
    }

    @Test func localPeopleAnonymousOccupantsAndRoomsHaveNoMarker() {
        #expect(RemoteUser.marker(for: bob, accountDomain: domain) == nil)
        #expect(RemoteUser.marker(for: nil, accountDomain: domain) == nil, "an anonymous occupant has no address")
        #expect(RemoteUser.marker(for: bare("remote.example"), accountDomain: domain) == nil, "a server is not a person")
        #expect(RemoteUser.marker(for: ann, accountDomain: nil) == nil, "without an account domain nobody is remote")
        let remoteRoom = bare("lobby@muc.remote.example")
        #expect(RemoteUser.marker(for: remoteRoom, accountDomain: domain, isRoom: { $0 == remoteRoom }) == nil)
    }

    // MARK: - The policy

    @Test func onlyARemotePersonIsLookedUp() {
        var policy = makePolicy(ManualClock(), isRoom: { $0.localpart == "lobby" })
        #expect(policy.request(bob) == .skip(.notRemote))
        #expect(policy.request(bare("lobby@muc.remote.example")) == .skip(.notRemote))
        #expect(policy.request(bare("remote.example")) == .skip(.notRemote))
        #expect(policy.request(ann) == .lookup)
    }

    @Test func aLookupInFlightIsNotRepeated() {
        var policy = makePolicy(ManualClock())
        #expect(policy.request(ann) == .lookup)
        #expect(policy.request(ann) == .skip(.inFlight))
    }

    @Test func aFoundNameIsNeverLookedUpAgain() {
        let clock = ManualClock()
        var policy = makePolicy(clock)
        _ = policy.request(ann)
        policy.finish(ann, .found)
        clock.advance(24 * 3600)
        #expect(policy.request(ann) == .skip(.known))
    }

    @Test func aMissingProfileWaitsTenMinutes() {
        let clock = ManualClock()
        var policy = makePolicy(clock)
        _ = policy.request(ann)
        policy.finish(ann, .missing)
        clock.advance(RemoteNamePolicy.negativeTTL - 1)
        #expect(policy.request(ann) == .skip(.cooling))
        clock.advance(1)
        #expect(policy.request(ann) == .lookup)
    }

    @Test func aServerErrorWaitsLonger() {
        let clock = ManualClock()
        var policy = makePolicy(clock)
        _ = policy.request(ann)
        policy.finish(ann, .refused)
        clock.advance(RemoteNamePolicy.negativeTTL)
        #expect(policy.request(ann) == .skip(.cooling))
        clock.advance(RemoteNamePolicy.refusedTTL - RemoteNamePolicy.negativeTTL)
        #expect(policy.request(ann) == .lookup)
    }

    @Test func atMostFourLookupsRunAtOnce() {
        var policy = makePolicy(ManualClock())
        for index in 0..<RemoteNamePolicy.maxInFlight {
            #expect(policy.request(bare("u\(index)@remote.example")) == .lookup)
        }
        let late = bare("late@remote.example")
        #expect(policy.request(late) == .skip(.busy))
        policy.finish(bare("u0@remote.example"), .missing)
        #expect(policy.request(late) == .lookup)
    }

    @Test func lookupsPerMinuteAreBounded() {
        let clock = ManualClock()
        var policy = makePolicy(clock)
        for index in 0..<RemoteNamePolicy.maxPerWindow {
            let jid = bare("u\(index)@remote.example")
            #expect(policy.request(jid) == .lookup)
            policy.finish(jid, .found)
        }
        let over = bare("over@remote.example")
        #expect(policy.request(over) == .skip(.overBudget))
        clock.advance(RemoteNamePolicy.window)
        #expect(policy.request(over) == .lookup)
    }

    // MARK: - The resolver

    @Test func aNameIsTheFullNameElseTheNickname() {
        #expect(RemoteNameResolver.name(in: ProfileDetails(fullName: " Ann Lee ", nickname: "annie")) == "Ann Lee")
        #expect(RemoteNameResolver.name(in: ProfileDetails(fullName: "  ", nickname: "annie")) == "annie")
        #expect(RemoteNameResolver.name(in: ProfileDetails(bio: "hello")) == nil)
        #expect(RemoteNameResolver.name(in: nil) == nil)
    }

    @Test func aMissingNameIsLookedUpOnceAndThenShownEverywhere() async {
        let names = DisplayNameStore()
        names.accountDomain = domain
        var asked: [BareJID] = []
        let resolver = RemoteNameResolver(
            policy: RemoteNamePolicy(accountDomain: domain),
            names: names,
            fetch: { jid in
                asked.append(jid)
                return ProfileDetails(fullName: "Ann Lee")
            }
        )
        names.onUnknown = { [weak resolver] in resolver?.resolve($0) }

        #expect(names.name(of: ann) == "ann", "the address shows until the profile answers")
        #expect(names.displayName(of: ann) == nil)
        for _ in 0..<50 where names.displayName(of: ann) == nil { await Task.yield() }

        #expect(names.name(of: ann) == "Ann Lee")
        #expect(asked == [ann], "asked once however often the name was read")
        #expect(names.displayName(of: bob) == nil)
        #expect(asked == [ann], "a local person is never looked up")
    }

    @Test func aProfileThatFailsLeavesTheAddressAndIsNotAskedAgainAtOnce() async {
        let names = DisplayNameStore()
        var asked = 0
        let resolver = RemoteNameResolver(
            policy: RemoteNamePolicy(accountDomain: domain),
            names: names,
            fetch: { _ in
                asked += 1
                throw PortError.rejected
            }
        )
        names.onUnknown = { [weak resolver] in resolver?.resolve($0) }
        _ = names.displayName(of: ann)
        for _ in 0..<20 { await Task.yield() }
        _ = names.displayName(of: ann)
        for _ in 0..<20 { await Task.yield() }
        #expect(asked == 1)
        #expect(names.name(of: ann) == "ann")
    }
}

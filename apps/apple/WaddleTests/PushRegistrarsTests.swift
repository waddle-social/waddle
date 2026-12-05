import Foundation
@testable import WaddleKit
import XCTest
@testable import Waddle

/// One device token, several accounts: each registers with its own push
/// service through its own session.
@MainActor
final class PushRegistrarsTests: XCTestCase {
    private struct Signed {
        let account: Account
        let port: FakePort
        let coordinator: SessionCoordinator
        var owner: PushRegistrationStore.Owner { .init(server: account.origin, account: account.jid) }
    }

    private let token = Data([0xAB, 0xCD])
    private var signedIn: [Signed] = []
    private var registrars: PushRegistrars!

    override func setUp() async throws {
        signedIn = []
        registrars = PushRegistrars(kind: .alert)
        registrars.attach(PushRegistrars.Source(
            accounts: { [unowned self] in signedIn.map(\.account) },
            coordinator: { [unowned self] key in signedIn.first { $0.account.key == key }?.coordinator }
        ))
    }

    override func tearDown() async throws {
        for entry in signedIn { PushRegistrationStore.forget(entry.owner) }
    }

    @discardableResult
    private func signIn(_ name: String) -> Signed {
        let jid = BareJID(parsing: "penguin@\(name).waddle.test")!
        let port = FakePort()
        port.pushRegistrationResult = PushRegistration(serviceJID: "push.\(name).waddle.test", node: name, deviceID: name)
        let coordinator = SessionCoordinator(account: AccountIdentity(jid: jid, nick: "penguin"), port: port)
        coordinator.status.connection = .online
        let entry = Signed(
            account: Account(origin: URL(string: "https://\(name).push-registrars.waddle.test")!, jid: jid),
            port: port, coordinator: coordinator)
        signedIn.append(entry)
        return entry
    }

    func testANewTokenRegistersEveryAccountWithItsOwnService() async throws {
        let a = signIn("a")
        let b = signIn("b")
        registrars.didRegister(deviceToken: token)
        try await eventually { a.port.pushRegistrationRequests == ["abcd"] && b.port.pushRegistrationRequests == ["abcd"] }
        try await eventually {
            PushRegistrationStore.registration(for: a.owner)?.node == "a"
                && PushRegistrationStore.registration(for: b.owner)?.node == "b"
        }
    }

    /// The device repeats its token each time it is asked. An account that
    /// reconnected renews its registration; the others are left alone.
    func testARepeatedTokenRenewsOnlyTheAccountThatCameOnline() async throws {
        let a = signIn("a")
        let b = signIn("b")
        registrars.didRegister(deviceToken: token)
        try await eventually {
            PushRegistrationStore.registration(for: a.owner) != nil && PushRegistrationStore.registration(for: b.owner) != nil
        }
        await settle()

        registrars.accountCameOnline(b.account.key)
        registrars.didRegister(deviceToken: token)
        try await eventually { b.port.enabledPush.count == 1 }
        await settle()
        XCTAssertEqual(a.port.enabledPush, [])
        XCTAssertEqual(a.port.pushRegistrationRequests, ["abcd"])
    }

    func testAnAccountAddedLaterRegistersWithTheTokenTheDeviceAlreadyGave() async throws {
        let a = signIn("a")
        registrars.didRegister(deviceToken: token)
        try await eventually { PushRegistrationStore.registration(for: a.owner) != nil }

        let b = signIn("b")
        registrars.accountCameOnline(b.account.key)
        try await eventually { PushRegistrationStore.registration(for: b.owner)?.node == "b" }
        XCTAssertEqual(a.port.pushRegistrationRequests, ["abcd"])
    }

    func testTurningPushOffRetiresEveryAccountsRegistration() async throws {
        let a = signIn("a")
        let b = signIn("b")
        registrars.didRegister(deviceToken: token)
        try await eventually {
            PushRegistrationStore.registration(for: a.owner) != nil && PushRegistrationStore.registration(for: b.owner) != nil
        }
        registrars.turnOff()
        try await eventually { a.port.disabledPush.count == 1 && b.port.disabledPush.count == 1 }
        XCTAssertNil(PushRegistrationStore.registration(for: a.owner))
        XCTAssertNil(PushRegistrationStore.registration(for: b.owner))
    }

    private func settle() async {
        for _ in 0..<50 { await Task.yield() }
    }

    private func eventually(
        _ condition: @MainActor () -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        for _ in 0..<2000 {
            if condition() { return }
            await Task.yield()
        }
        XCTFail("The condition never held", file: file, line: line)
        throw CancellationError()
    }
}

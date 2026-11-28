import Foundation
import WaddleKit

/// XEP-0357 push, with credentials registered over XEP-0050 at the push
/// service the account's own domain lists.
extension FFIXmppPort {
    /// Discovered once per session by the Rust client; `nil` when the
    /// account's server lists no push service or the lookup failed.
    func pushServiceJID() async -> String? {
        do {
            return try await client.accountServices().push
        } catch {
            BridgeLog.debug("account services lookup failed: \(error)")
            return nil
        }
    }

    /// Registers the APNs token, then enables XEP-0357 for the assigned
    /// node. If enabling fails the device registration is withdrawn: the
    /// node may already be enabled by a sibling device, and a caller
    /// holding no registration could never disable it.
    func registerPush(deviceToken: String, environment: PushEnvironment, appID: String) async -> PushRegistration? {
        guard let service = await pushServiceJID() else { return nil }
        let registered = await client.registerPushDevice(
            pushServiceJid: service,
            appId: appID,
            environment: FFIOutbound.pushEnvironment(environment),
            credentials: .apns(deviceToken: deviceToken)
        )
        guard let registered else { return nil }
        guard await client.enablePushNotifications(pushServiceJid: service, node: registered.node) else {
            _ = await client.disablePushDevice(pushServiceJid: service, node: registered.node, deviceId: registered.deviceId)
            return nil
        }
        return PushRegistration(serviceJID: service, node: registered.node, deviceID: registered.deviceId)
    }

    /// Per-device opt-out; sibling devices on the node keep receiving.
    func disablePush(_ registration: PushRegistration) async -> Bool {
        await client.disablePushDevice(
            pushServiceJid: registration.serviceJID,
            node: registration.node,
            deviceId: registration.deviceID
        )
    }

    func enablePush(_ registration: PushRegistration) async -> Bool {
        await client.enablePushNotifications(pushServiceJid: registration.serviceJID, node: registration.node)
    }
}

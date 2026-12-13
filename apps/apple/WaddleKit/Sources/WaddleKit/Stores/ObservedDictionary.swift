import Observation

/// A row reading one avatar or occupant follows just that key, even when
/// it is missing. Readers of the entire collection still see every change.
@MainActor
@Observable
final class ObservedDictionary<Key: Hashable & Sendable, Value: Equatable> {
    @ObservationIgnored private var storage: [Key: Value] = [:]
    private var generation = 0

    var all: [Key: Value] {
        access(keyPath: \.all)
        return storage
    }

    subscript(key: Key) -> Value? {
        get {
            _ = generation
            access(keyPath: \ObservedDictionary.[key])
            return storage[key]
        }
        set {
            guard storage[key] != newValue else { return }
            withMutation(keyPath: \.all) {
                withMutation(keyPath: \ObservedDictionary.[key]) {
                    storage[key] = newValue
                }
            }
        }
    }

    func removeAll() {
        guard !storage.isEmpty else { return }
        withMutation(keyPath: \.all) {
            // Wake all individual readers once without walking the keys.
            generation += 1
            storage.removeAll()
        }
    }
}

import Foundation

/// Chronological chunks. Each chunk owns its boundary even when its first row changes.
struct TimelineChunks {
    static let size = 5

    struct Chunk: Identifiable, Equatable {
        let id = UUID()
        var rowIDs: [String]
    }

    private(set) var chunks: [Chunk] = []

    mutating func update(_ rowIDs: [String]) {
        let oldIDs = chunks.flatMap(\.rowIDs)
        guard oldIDs != rowIDs else { return }
        // Match the stack's first-entry lookup; a duplicate must not create
        // another view with the same presentation identity.
        var seen = Set<String>(minimumCapacity: rowIDs.count)
        let rowIDs = rowIDs.filter { seen.insert($0).inserted }
        guard oldIDs != rowIDs else { return }

        if !oldIDs.isEmpty, rowIDs.starts(with: oldIDs) {
            append(rowIDs.dropFirst(oldIDs.count))
            return
        }
        if !oldIDs.isEmpty, rowIDs.suffix(oldIDs.count).elementsEqual(oldIDs) {
            prepend(rowIDs.dropLast(oldIDs.count))
            return
        }

        let retained = oldIDs.filter { seen.contains($0) }
        guard let first = retained.first, let start = rowIDs.firstIndex(of: first) else {
            chunks = []
            append(rowIDs[...])
            return
        }
        guard rowIDs.dropFirst(start).prefix(retained.count).elementsEqual(retained) else {
            reconcileInterior(rowIDs, retained: retained)
            return
        }

        if retained.count != oldIDs.count {
            chunks = chunks.compactMap { chunk in
                var chunk = chunk
                chunk.rowIDs.removeAll { !seen.contains($0) }
                return chunk.rowIDs.isEmpty ? nil : chunk
            }
        }
        prepend(rowIDs[..<start])
        append(rowIDs[(start + retained.count)...])
    }

    private mutating func reconcileInterior(_ rowIDs: [String], retained: [String]) {
        let origins = Dictionary(uniqueKeysWithValues: chunks.enumerated().flatMap { index, chunk in
            chunk.rowIDs.map { ($0, index) }
        })
        let ordered = rowIDs.filter { origins[$0] != nil }
        let positions = Dictionary(uniqueKeysWithValues: ordered.enumerated().map { ($0.element, $0.offset) })
        let intact = Set(chunks.indices.filter { index in
            let offsets = chunks[index].rowIDs.compactMap { positions[$0] }
            guard let first = offsets.first else { return false }
            return offsets.enumerated().allSatisfy { $0.element == first + $0.offset }
        })
        // The common subsequence anchors rows to their original chunks. An
        // intact chunk keeps its rows even if the whole chunk moved.
        let moved = Set(ordered.difference(from: retained).removals.compactMap { change -> String? in
            if case let .remove(_, id, _) = change { return id }
            return nil
        })
        guard let first = ordered.first, let last = ordered.last,
              let start = rowIDs.firstIndex(of: first), let end = rowIDs.lastIndex(of: last) else { return }
        let rows = Array(rowIDs[start...end])
        let anchors = rows.map { id -> Int? in
            guard let origin = origins[id], intact.contains(origin) || !moved.contains(id) else { return nil }
            return origin
        }
        guard let firstAnchor = anchors.firstIndex(where: { $0 != nil }),
              var owner = anchors[firstAnchor] else { return }
        var nextAnchor: Int? = firstAnchor
        var groups: [(owner: Int, rows: [String])] = []
        for index in rows.indices {
            if let anchor = anchors[index] {
                owner = anchor
                nextAnchor = anchors[(index + 1)...].firstIndex { $0 != nil }
            } else if let origin = origins[rows[index]],
                      let nextAnchor, origin == anchors[nextAnchor] {
                // Reordering within one chunk should not move a row into its
                // preceding neighbour just because it now starts its chunk.
                owner = origin
            }
            if let last = groups.indices.last, groups[last].owner == owner {
                groups[last].rows.append(rows[index])
            } else {
                groups.append((owner, [rows[index]]))
            }
        }

        chunks = groups.map { group in
            var original = chunks[group.owner]
            let before = original.rowIDs.filter { positions[$0] != nil }
            let after = group.rows.filter { origins[$0] != nil }
            // Only invalidate identity for a reorder or a move between
            // chunks. New rows and removals leave retained row state alive.
            guard before == after else { return Chunk(rowIDs: group.rows) }
            original.rowIDs = group.rows
            return original
        }
        prepend(rowIDs[..<start])
        append(rowIDs[(end + 1)...])
    }

    private mutating func prepend(_ rows: ArraySlice<String>) {
        guard !rows.isEmpty, let oldest = chunks.first else { return }
        let fill = min(rows.count, max(0, Self.size - oldest.rowIDs.count))
        if fill > 0 { chunks[0].rowIDs.insert(contentsOf: rows.suffix(fill), at: 0) }
        var remaining = rows.dropLast(fill)
        var older: [Chunk] = []
        while !remaining.isEmpty {
            let next = remaining.suffix(Self.size)
            older.append(Chunk(rowIDs: Array(next)))
            remaining = remaining.dropLast(next.count)
        }
        chunks.insert(contentsOf: older.reversed(), at: 0)
    }

    private mutating func append(_ rows: ArraySlice<String>) {
        var remaining = rows
        if let newest = chunks.indices.last {
            let fill = min(rows.count, max(0, Self.size - chunks[newest].rowIDs.count))
            if fill > 0 {
                chunks[newest].rowIDs.append(contentsOf: remaining.prefix(fill))
                remaining = remaining.dropFirst(fill)
            }
        }
        while !remaining.isEmpty {
            let next = remaining.prefix(Self.size)
            chunks.append(Chunk(rowIDs: Array(next)))
            remaining = remaining.dropFirst(next.count)
        }
    }
}

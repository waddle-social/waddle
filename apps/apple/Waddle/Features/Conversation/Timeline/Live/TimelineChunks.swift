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

        if !oldIDs.isEmpty, rowIDs.starts(with: oldIDs) {
            append(rowIDs.dropFirst(oldIDs.count))
            return
        }
        if !oldIDs.isEmpty, rowIDs.suffix(oldIDs.count).elementsEqual(oldIDs) {
            prepend(rowIDs.dropLast(oldIDs.count))
            return
        }

        let present = Set(rowIDs)
        let retained = oldIDs.filter { present.contains($0) }
        guard let first = retained.first, let start = rowIDs.firstIndex(of: first),
              rowIDs.dropFirst(start).prefix(retained.count).elementsEqual(retained) else {
            chunks = []
            append(rowIDs[...])
            return
        }

        if retained.count != oldIDs.count {
            chunks = chunks.compactMap { chunk in
                var chunk = chunk
                chunk.rowIDs.removeAll { !present.contains($0) }
                return chunk.rowIDs.isEmpty ? nil : chunk
            }
        }
        prepend(rowIDs[..<start])
        append(rowIDs[(start + retained.count)...])
    }

    private mutating func prepend(_ rows: ArraySlice<String>) {
        guard !rows.isEmpty, let oldest = chunks.first else { return }
        let fill = min(rows.count, Self.size - oldest.rowIDs.count)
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
            let fill = min(rows.count, Self.size - chunks[newest].rowIDs.count)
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

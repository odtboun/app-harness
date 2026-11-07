import Foundation

/// Server-sent-events frame parser.
///
/// Operates on raw bytes, not lines: `URLSession.AsyncBytes.lines` collapses blank
/// lines, which is exactly the delimiter SSE uses, so parsing must see the byte
/// stream. Pure logic, unit-testable without a socket.
public struct SSEParser {
    public struct Frame: Sendable, Equatable {
        public let id: Int
        public let type: String
        public let data: String
    }

    private var buffer = Data()
    private var eventType = "message"
    private var eventId = 0
    private var data = ""

    public init() {}

    public mutating func feed(_ chunk: Data) -> [Frame] {
        buffer.append(chunk)
        var frames: [Frame] = []
        while let range = buffer.range(of: Data("\n\n".utf8)) {
            let rawData = buffer[buffer.startIndex..<range.lowerBound]
            buffer = Data(buffer[range.upperBound...])
            if let frame = parseFrame(String(decoding: rawData, as: UTF8.self)) {
                frames.append(frame)
            }
        }
        return frames
    }

    public mutating func feed(_ chunk: String) -> [Frame] {
        feed(Data(chunk.utf8))
    }

    private mutating func parseFrame(_ raw: String) -> Frame? {
        for line in raw.replacingOccurrences(of: "\r\n", with: "\n").split(separator: "\n", omittingEmptySubsequences: false) {
            let text = String(line)
            if text.hasPrefix("id:") {
                eventId = Int(text.dropFirst(3).trimmingCharacters(in: .whitespaces)) ?? eventId
            } else if text.hasPrefix("event:") {
                eventType = text.dropFirst(6).trimmingCharacters(in: .whitespaces)
            } else if text.hasPrefix("data:") {
                data += text.dropFirst(5).trimmingCharacters(in: .whitespaces)
            }
        }
        defer { eventType = "message"; data = "" }
        guard !data.isEmpty else { return nil }
        return Frame(id: eventId, type: eventType, data: data)
    }
}

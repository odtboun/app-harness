import Foundation

/// A minimal JSON value so responses with free-form payloads (run output, event
/// data, approval payloads) stay decodable without a schema per workflow.
public enum JSONValue: Codable, Sendable, Equatable {
    case null
    case bool(Bool)
    case number(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let value = try? container.decode(Bool.self) {
            self = .bool(value)
        } else if let value = try? container.decode(Double.self) {
            self = .number(value)
        } else if let value = try? container.decode(String.self) {
            self = .string(value)
        } else if let value = try? container.decode([JSONValue].self) {
            self = .array(value)
        } else if let value = try? container.decode([String: JSONValue].self) {
            self = .object(value)
        } else {
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "unsupported JSON")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .null: try container.encodeNil()
        case .bool(let value): try container.encode(value)
        case .number(let value): try container.encode(value)
        case .string(let value): try container.encode(value)
        case .array(let value): try container.encode(value)
        case .object(let value): try container.encode(value)
        }
    }

    // Convenience accessors used by app code.
    public var stringValue: String? {
        if case .string(let value) = self { return value }
        return nil
    }
    public var doubleValue: Double? {
        if case .number(let value) = self { return value }
        return nil
    }
    public var boolValue: Bool? {
        if case .bool(let value) = self { return value }
        return nil
    }
    public var arrayValue: [JSONValue]? {
        if case .array(let value) = self { return value }
        return nil
    }
    public var objectValue: [String: JSONValue]? {
        if case .object(let value) = self { return value }
        return nil
    }
    public subscript(key: String) -> JSONValue? {
        objectValue?[key]
    }
}

public struct LeftspinUser: Codable, Sendable {
    public let id: String
    public let externalId: String
}

public struct LeftspinApp: Codable, Sendable {
    public let id: String
    public let name: String
    public let slug: String
}

public struct LeftspinRuntime: Codable, Sendable {
    public let llmProvider: String
    public let mediaProvider: String
    public let liveLlm: Bool
    public let liveMedia: Bool
}

public struct LeftspinSession: Codable, Sendable {
    public let token: String
    public let expiresAt: Int
    public let user: LeftspinUser
    public let app: LeftspinApp
    public let runtime: LeftspinRuntime

    public var expiresAtDate: Date { Date(timeIntervalSince1970: TimeInterval(expiresAt)) }
}

public enum RunStatus: String, Codable, Sendable {
    case queued, running, waiting, completed, failed, canceled
}

public struct RunSummary: Codable, Sendable {
    public let id: String
    public let workflow: String
    public let status: RunStatus
    public let input: JSONValue?
    public let output: JSONValue?
    public let error: String?
    public let attempts: Int?
    public let costMicros: Int?
    public let createdAt: String?
    public let finishedAt: String?
    public let waitingOn: JSONValue?

    /// Convenience for the chat workflow.
    public var text: String? { output?["text"]?.stringValue }
    public var published: Bool? { output?["published"]?.boolValue }
}

public struct RunStep: Codable, Sendable {
    public let name: String
    public let status: String
    public let attempt: Int
    public let error: String?
    public let startedAt: String?
    public let finishedAt: String?
}

public struct Approval: Codable, Sendable, Identifiable {
    public let id: String
    public let step: String
    public let status: String
    public let payload: JSONValue?
    public var isPending: Bool { status == "pending" }
}

public struct Artifact: Codable, Sendable, Identifiable {
    public let id: String
    public let kind: String
    public let contentType: String
    public let size: Int
    public let meta: JSONValue?
}

public struct SideEffect: Codable, Sendable {
    public let kind: String
    public let status: String
    public let idempotencyKey: String
    public let result: JSONValue?
}

public struct RunDetail: Sendable {
    public let run: RunSummary
    public let steps: [RunStep]
    public let approvals: [Approval]
    public let artifacts: [Artifact]
    public let sideEffects: [SideEffect]

    public var pendingApproval: Approval? { approvals.first(where: { $0.isPending }) }
}

public struct RunHandle: Codable, Sendable {
    public let runId: String
    public let status: String
    public let streamUrl: String
}

public struct RunEvent: Sendable {
    public let seq: Int
    public let type: String
    public let data: JSONValue

    public var delta: String? { data["delta"]?.stringValue }
    public var percent: Int? { data["percent"]?.doubleValue.map { Int($0) } }
    public var step: String? { data["step"]?.stringValue }
}

public struct MemoryEntry: Codable, Sendable {
    public let key: String
    public let value: JSONValue
    public let updatedAt: String?
}

public struct UsageBucket: Codable, Sendable {
    public let kind: String
    public let quantity: Double
    public let costMicros: Int
    public let events: Int
}

public struct UsageUser: Codable, Sendable {
    public let costMicros: Int
    public let byKind: [UsageBucket]
}

public struct UsageApp: Codable, Sendable {
    public let spendMicros: Int
    public let protectedUsers: Int
    public let plan: String?
    public let limits: JSONValue?
}

public struct UsageReport: Codable, Sendable {
    public let window: String
    public let user: UsageUser
    public let app: UsageApp
}

public struct LedgerEntry: Codable, Sendable {
    public let actor: String
    public let action: String
    public let resource: String
    public let hash: String
    public let createdAt: String?
}

public struct LedgerVerification: Codable, Sendable {
    public let valid: Bool
    public let checked: Int
    public let head: String?
}

public struct LedgerReport: Codable, Sendable {
    public let entries: [LedgerEntry]
    public let verification: LedgerVerification?
}

public enum LeftspinClientError: Error, LocalizedError, Sendable {
    case http(status: Int, code: String, message: String)
    case decoding(String)
    case transport(String)
    case unauthorized

    public var errorDescription: String? {
        switch self {
        case .http(_, _, let message): return message
        case .decoding(let detail): return "could not decode response: \(detail)"
        case .transport(let detail): return "network error: \(detail)"
        case .unauthorized: return "session expired"
        }
    }

    public var code: String {
        switch self {
        case .http(_, let code, _): return code
        case .decoding: return "bad_response"
        case .transport: return "transport"
        case .unauthorized: return "unauthorized"
        }
    }
}

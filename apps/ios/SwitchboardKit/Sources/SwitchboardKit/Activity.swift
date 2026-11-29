import Foundation

/// Where home tiles get their last line: the hub's activity list for machines it covers, else
/// the agent's conversation, read at most every `FallbackPacer.interval`.
public struct TileLines: Sendable, Equatable {
    public enum Line: Equatable, Sendable {
        /// From the activity list; nil when the agent has said nothing yet.
        case known(String?)
        /// Its machine can't say, or the hub is older: read the conversation.
        case unknown
    }

    let machines: Set<String>
    let bySession: [String: String?]
    let byAgent: [String: String?]
    /// The model of each agent's last reply, as its log names it.
    let modelBySession: [String: String]
    let modelByAgent: [String: String]

    /// Nil when the hub sent no activity, as older hubs don't.
    public init?(_ list: Schemas.Agents) {
        guard let activity = list.activity else { return nil }
        machines = Set(list.activityMachines ?? [])
        var bySession: [String: String?] = [:]
        var byAgent: [String: String?] = [:]
        var modelBySession: [String: String] = [:]
        var modelByAgent: [String: String] = [:]
        for a in activity {
            if let s = a.sessionId {
                bySession[s] = a.line
                modelBySession[s] = a.model
            }
            byAgent["\(a.machineId)/\(a.name)"] = a.line
            modelByAgent["\(a.machineId)/\(a.name)"] = a.model
        }
        self.bySession = bySession
        self.byAgent = byAgent
        self.modelBySession = modelBySession
        self.modelByAgent = modelByAgent
    }

    /// The model of the agent's last reply, when its machine said.
    public func model(for agent: HerdrSession.Agent) -> String? {
        switch agent {
        case .task(let s): modelBySession[s.id]
        case .live(let a): modelByAgent["\(a.machineId)/\(a.name)"]
        case .ended: nil
        }
    }

    public func line(for agent: HerdrSession.Agent) -> Line {
        switch agent {
        case .task(let s):
            guard machines.contains(s.machineId) else { return .unknown }
            return .known(bySession[s.id] ?? nil)
        case .live(let a):
            guard machines.contains(a.machineId) else { return .unknown }
            return .known(byAgent["\(a.machineId)/\(a.name)"] ?? nil)
        case .ended:
            return .known(nil)
        }
    }
}

/// When each tile last read its conversation, so one activity doesn't cover reads it at most
/// every `interval`.
public struct FallbackPacer: Sendable {
    public static let interval: TimeInterval = 30
    var last: [String: Date] = [:]

    public init() {}

    /// Whether tile `id` may read now; if so, the read counts from `now`.
    public mutating func due(_ id: String, now: Date = Date()) -> Bool {
        if let at = last[id], now.timeIntervalSince(at) < Self.interval { return false }
        last[id] = now
        return true
    }
}

/// The small tag beside an agent: its model's short name, else which agent it is.
public enum AgentTag {
    /// `claude-opus-5-5` reads `Opus 5.5`, `gpt-5.5-codex` reads `GPT-5.5 Codex`; anything else as is.
    public static func short(_ model: String) -> String {
        let id = model.split(separator: "[").first.map(String.init) ?? model
        if id.hasPrefix("claude-") {
            var parts = id.dropFirst(7).split(separator: "-").map(String.init)
            // A dated id ends in its release day, e.g. `-20251001`.
            if let last = parts.last, last.count == 8, last.allSatisfy(\.isNumber) { parts.removeLast() }
            let family = parts.first { !$0.allSatisfy(\.isNumber) }
            let version = parts.filter { $0.allSatisfy(\.isNumber) }.joined(separator: ".")
            guard let family else { return id }
            return [family.prefix(1).uppercased() + family.dropFirst(), version].filter { !$0.isEmpty }.joined(separator: " ")
        }
        if id.hasPrefix("gpt-") {
            let parts = id.dropFirst(4).split(separator: "-").map(String.init)
            guard let version = parts.first else { return id }
            return (["GPT-\(version)"] + parts.dropFirst().map { $0.prefix(1).uppercased() + $0.dropFirst() }).joined(separator: " ")
        }
        return id
    }

    /// What the tag says: the model when known, else `Claude` or `Codex`, else nothing.
    public static func text(model: String?, kind: String?) -> String? {
        if let model, !model.isEmpty { return short(model) }
        switch kind {
        case "claude", "claude-code": return "Claude"
        case "codex": return "Codex"
        default: return nil
        }
    }
}

extension HerdrSession.Agent {
    /// Its agent, as Herdr or the session says: `claude` or `codex`.
    public var agentKind: String? {
        switch self {
        case .task(let s): s.agent
        case .live(let a): a.kind
        case .ended(let e): e.kind
        }
    }
}

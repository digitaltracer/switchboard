import Foundation
import Testing
@testable import SwitchboardKit

private func decode<T: Decodable>(_ json: String) throws -> T {
    try JSONDecoder().decode(T.self, from: Data(json.utf8))
}

private func session(_ id: String, machine: String = "mac") throws -> Schemas.Session {
    try decode("""
    {"id":"\(id)","label":"kraft-\(id)","project_id":"kraft","machine_id":"\(machine)","machine_status":"ready",
     "agent":"claude","lifecycle":"running","agent_status":"working","hook_failed":false,"revision":1,
     "created_at":0,"updated_at":0,"muted":false,"notifies":true,"pending_approvals":[]}
    """)
}

private func live(_ name: String, machine: String = "mac") throws -> Schemas.AgentView {
    try decode(#"{"machine_id":"\#(machine)","name":"\#(name)","agent_status":"working"}"#)
}

private let withActivity = """
{"agents": [{"machine_id":"mac","name":"crm/claude","agent_status":"working"},
            {"machine_id":"vps","name":"api/codex","agent_status":"working"}],
 "ended": [],
 "activity": [{"machine_id":"mac","name":"crm/claude","line":"Ran cargo test","at":"2026-11-07T09:00:00Z"},
              {"machine_id":"mac","name":"crm/w1:p2"},
              {"machine_id":"mac","name":"sb-9f3c","session_id":"9f3c","line":"Tests pass."}],
 "activity_machines": ["mac"]}
"""

@Test func tilesReadTheirLineFromActivity() throws {
    let lines = try #require(TileLines(try decode(withActivity)))
    #expect(lines.line(for: .live(try live("crm/claude"))) == .known("Ran cargo test"))
    #expect(lines.line(for: .task(try session("9f3c"))) == .known("Tests pass."))
    #expect(lines.line(for: .live(try live("crm/w1:p2"))) == .known(nil), "no line yet means none, not a read")
    #expect(lines.line(for: .live(try live("api/codex", machine: "vps"))) == .unknown, "an older runner's machine")
    #expect(lines.line(for: .task(try session("0000", machine: "vps"))) == .unknown)
}

@Test func anOlderHubGivesNoActivity() throws {
    let old: Schemas.Agents = try decode(#"{"agents":[],"ended":[]}"#)
    #expect(TileLines(old) == nil)
}

@Test func aTileOutsideActivityReadsItsConversationAtMostEvery30Seconds() {
    var pacer = FallbackPacer()
    let t0 = Date(timeIntervalSince1970: 1000)
    let at = { (id: String, s: TimeInterval) in pacer.due(id, now: t0.addingTimeInterval(s)) }
    #expect(at("a", 0) == true)
    #expect(at("a", 5) == false)
    #expect(at("b", 5) == true, "each tile on its own")
    #expect(at("a", 29) == false)
    #expect(at("a", 30) == true)
}

@Test func anAgentsTagIsItsModelsShortNameOrWhichAgentItIs() {
    #expect(AgentTag.short("claude-opus-5-5") == "Opus 5.5")
    #expect(AgentTag.short("claude-sonnet-4-5-20250929") == "Sonnet 4.5")
    #expect(AgentTag.short("claude-3-5-haiku-20241022") == "Haiku 3.5")
    #expect(AgentTag.short("claude-opus-4-6[1m]") == "Opus 4.6")
    #expect(AgentTag.short("gpt-5.5-codex") == "GPT-5.5 Codex")
    #expect(AgentTag.short("gpt-6.2-astra") == "GPT-6.2 Astra")
    #expect(AgentTag.short("o3") == "o3")
    #expect(AgentTag.text(model: nil, kind: "claude") == "Claude")
    #expect(AgentTag.text(model: nil, kind: "codex") == "Codex")
    #expect(AgentTag.text(model: nil, kind: "zsh") == nil)
    #expect(AgentTag.text(model: "claude-haiku-5-5", kind: "claude") == "Haiku 5.5")
}

@Test func theModelComesWithTheActivity() throws {
    let list: Schemas.Agents = try JSONDecoder().decode(Schemas.Agents.self, from: Data(#"""
    {"agents":[{"machine_id":"mac","name":"hc/search","agent_status":"working","kind":"claude"}],
     "activity":[{"machine_id":"mac","name":"hc/search","line":"Ran ls","model":"claude-opus-5-5"},
                 {"machine_id":"mac","name":"sb-1","session_id":"s1","model":"gpt-5.5-codex"}],
     "activity_machines":["mac"]}
    """#.utf8))
    let lines = try #require(TileLines(list))
    #expect(lines.model(for: .live(list.agents[0])) == "claude-opus-5-5")
}

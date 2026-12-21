import Foundation
import Testing
@testable import SwitchboardKit

@Test func aWorktreesNameComesFromThePromptsTellingWords() {
    for (prompt, name) in [
        ("Fix the flaky retry test and tell me why it failed", "fix-flaky-retry-test-tell"),
        ("What is this?", "what"),
        ("Please, can you", "please-can-you"),
        ("Überarbeite die Café-Seite\nsecond line", "uberarbeite-die-cafe-seite"),
        ("", "")
    ] { #expect(WorktreeName.suggest(prompt) == name) }
}

@Test func aTypedWorktreeNameIsMadeSafe() {
    for (typed, name) in [
        ("Fix Login", "fix-login"),
        ("feat/udp page", "feat-udp-page"),
        ("--a..b--", "a.-b"),
        ("don't stop", "dont-stop"),
        ("v1.2.lock", "v1.2"),
        ("日本", "")
    ] { #expect(WorktreeName.clean(typed) == name) }
    #expect(WorktreeName.clean(String(repeating: "x", count: 80)).count == WorktreeName.maxLength)
}

private func open(_ json: String) throws -> [Schemas.SpaceView] {
    try JSONDecoder().decode([Schemas.SpaceView].self, from: Data(json.utf8))
}

@Test func aSpaceWithNoAgentIsListedAndTakesOne() throws {
    let spaces = AgentSpace.group(sessions: [], agents: [], ended: [], open: try open("""
    [{"machine_id":"mac","space_id":"sp1","name":"code-reviews","folders":[
        {"path":"~/work/app","project_id":"app"},{"path":"~/notes"},{"path":"~/work/app","project_id":"app"}]}]
    """), since: nil)
    #expect(spaces.count == 1)
    #expect(!spaces[0].isEnded && spaces[0].spaceId == "sp1" && spaces[0].title == "code-reviews")
    #expect(spaces[0].newAgent == .yes && spaces[0].rename == .yes)
    #expect(spaces[0].folders.map(\.path) == ["~/work/app", "~/notes"])
}

@Test func aListedSpaceJoinsItsAgentsAndTwoByOneNameStayAmbiguous() throws {
    let agent = try JSONDecoder().decode(Schemas.AgentView.self, from: Data(
        #"{"machine_id":"mac","name":"hc/search","herdr_session":"hc","agent_status":"idle","space":"atlas","space_id":"sp1"}"#.utf8))
    let one = #"{"machine_id":"mac","space_id":"sp1","name":"atlas","folders":[]}"#
    let two = #"{"machine_id":"mac","space_id":"sp2","name":"atlas","folders":[]}"#
    let joined = AgentSpace.group(sessions: [], agents: [agent], ended: [], open: try open("[\(one)]"), since: nil)
    #expect(joined.count == 1 && joined[0].live.count == 1 && joined[0].spaceId == "sp1")
    let both = AgentSpace.group(sessions: [], agents: [agent], ended: [], open: try open("[\(one),\(two)]"), since: nil)
    #expect(both.count == 1 && both[0].spaceId == nil)
    #expect(AgentSpace.group(sessions: [], agents: [], ended: [], open: try open("[\(one)]"), machine: "vps", since: nil).isEmpty)
}

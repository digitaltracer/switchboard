import Foundation
import Testing
@testable import SwitchboardKit

private func decode<T: Decodable>(_ json: String) throws -> T {
    try JSONDecoder().decode(T.self, from: Data(json.utf8))
}

private func session(_ id: String, project: String, lifecycle: String = "running") throws -> Schemas.Session {
    try decode("""
    {"id":"\(id)","label":"\(project)-\(id)","project_id":"\(project)","machine_id":"mac","machine_status":"ready",
     "agent":"claude","lifecycle":"\(lifecycle)","agent_status":"working","hook_failed":false,"revision":1,
     "created_at":0,"updated_at":0,"muted":false,"notifies":true,"pending_approvals":[]}
    """)
}

@Test func aStartOffersTheProjectsRunningSessionsToo() throws {
    let preview: Schemas.MessagePreview = try decode(
        #"{"outcome":"start","message":"Starts a new session in kraft on mac.","project_id":"kraft","machine_id":"mac","options":[]}"#
    )
    let sessions = [try session("9f3c", project: "kraft"), try session("1a2b", project: "switchboard"),
                    try session("0000", project: "kraft", lifecycle: "stopped")]
    let r = RouteOptions.build(preview: preview, sessions: sessions, context: nil)
    #expect(r.options.map(\.title) == ["New task in kraft", "Continue kraft-9f3c"])
    #expect(r.suggested == "start:kraft")
    #expect(r.options[0].action == .asPreviewed)
    #expect(r.options[1].action == .send(.session(sessions[0])))
}

@Test func aSendOffersANewTaskInTheSameProject() throws {
    let preview: Schemas.MessagePreview = try decode(
        #"{"outcome":"send","message":"Sends to kraft-9f3c.","target":{"kind":"session","session_id":"9f3c","machine_id":"mac","label":"kraft-9f3c"},"options":[]}"#
    )
    let r = RouteOptions.build(preview: preview, sessions: [try session("9f3c", project: "kraft")], context: nil)
    #expect(r.options.map(\.title) == ["Continue kraft-9f3c", "New task in kraft"])
    #expect(r.options[1].action == .start(projectId: "kraft"))
    #expect(r.options[0].verb == "Send to kraft-9f3c")
}

@Test func whenTheHubWouldAskThePageYouTypedOnIsPicked() throws {
    let preview: Schemas.MessagePreview = try decode(
        #"{"outcome":"choose_project","message":"Which project?","options":[{"label":"kraft","project_id":"kraft"},{"label":"niti","project_id":"niti"}]}"#
    )
    let context = Schemas.TargetView.agent(machine: "mac", name: "mono1/claude")
    let r = RouteOptions.build(preview: preview, sessions: [], context: context)
    #expect(r.options.map(\.title) == ["Continue mono1/claude", "New task in kraft", "New task in niti"])
    #expect(r.suggested == r.options[0].id)
    // From Home the hub has to ask, so nothing is picked.
    #expect(RouteOptions.build(preview: preview, sessions: [], context: nil).suggested == nil)
}

@Test func onASessionsPageItComesFirstAndAnotherIsASwitch() throws {
    let sessions = [try session("9f3c", project: "kraft"), try session("1a2b", project: "kraft")]
    let here = Schemas.TargetView.session(sessions[0])
    // The message named a project: the new task is offered, never first.
    let start: Schemas.MessagePreview = try decode(
        #"{"outcome":"start","message":"Starts a new session in kraft on mac.","project_id":"kraft","machine_id":"mac","options":[]}"#
    )
    let r = RouteOptions.build(preview: start, sessions: sessions, context: here)
    #expect(r.options.map(\.title) == ["Continue kraft-9f3c", "New task in kraft", "Switch to kraft-1a2b"])
    #expect(r.suggested == "send:9f3c")
    #expect(r.options[0].action == .send(here) && r.options[0].verb == "Send to kraft-9f3c")
    #expect(r.options[1].action == .asPreviewed, "picking the hub's choice sends as it previewed")
    #expect(r.options[2].verb == "Switch to kraft-1a2b and send")
    // The message named another session: you stay where you are unless you pick the switch.
    let other: Schemas.MessagePreview = try decode(
        #"{"outcome":"send","message":"Sends to kraft-1a2b.","target":{"kind":"session","session_id":"1a2b","machine_id":"mac","label":"kraft-1a2b"},"options":[]}"#
    )
    let s = RouteOptions.build(preview: other, sessions: sessions, context: here)
    #expect(s.options.map(\.title) == ["Continue kraft-9f3c", "Switch to kraft-1a2b", "New task in kraft"])
    #expect(s.suggested == "send:9f3c")
    // The hub agrees with the page: sent as previewed.
    let same: Schemas.MessagePreview = try decode(
        #"{"outcome":"send","message":"Sends to kraft-9f3c.","target":{"kind":"session","session_id":"9f3c","machine_id":"mac","label":"kraft-9f3c"},"options":[]}"#
    )
    let t = RouteOptions.build(preview: same, sessions: sessions, context: here)
    #expect(t.options.map(\.title) == ["Continue kraft-9f3c", "New task in kraft"])
    #expect(t.options[0].action == .asPreviewed)
}

@Test func aNewTaskCanBeAddedWhenTheHubWouldContinueAnAgent() throws {
    let preview: Schemas.MessagePreview = try decode(
        #"{"outcome":"send","message":"Sends to mono1/claude.","target":{"kind":"agent","machine_id":"mac","agent":"mono1/claude","label":"mono1/claude"},"options":[]}"#
    )
    let r = RouteOptions.build(preview: preview, sessions: [], context: nil)
    #expect(r.options.map(\.title) == ["Continue mono1/claude"])
    #expect(r.projectsWithoutNewTask(["kraft", "niti"]) == ["kraft", "niti"])
    let added = r.withNewTask(in: "kraft")
    #expect(added.options.map(\.title) == ["Continue mono1/claude", "New task in kraft"])
    #expect(added.options[1].action == .start(projectId: "kraft"))
    #expect(added.suggested == r.suggested)
    #expect(added.projectsWithoutNewTask(["kraft", "niti"]) == ["niti"])
    #expect(added.withNewTask(in: "kraft") == added)
}

@Test func changesDecodeWithoutCountsForNewFiles() throws {
    let c: Schemas.Changes = try decode(#"{"files":[{"path":"a.rs","added":3,"deleted":1},{"path":"new.rs"}],"truncated":false}"#)
    #expect(c.files.map(\.added) == [3, nil])
}

@Test func anAgentGoesByItsSpaceAndNameOrTitleOrKindOrPane() throws {
    let agents: Schemas.Agents = try decode(#"""
    {"agents":[{"machine_id":"mac","name":"meeting-booking/orchestrator","agent_status":"idle","title":"Ignored","space":"MindTickle Problem"},
               {"machine_id":"mac","name":"meeting-booking/w1:pE","kind":"claude","agent_status":"idle","title":"Release log errors","space":"MindTickle Problem"},
               {"machine_id":"mac","name":"db-pool/w1:p1","kind":"claude","agent_status":"idle","title":"  ","space":"inbound-se-backend"},
               {"machine_id":"mac","name":"mono1/claude","agent_status":"idle","space":"1"},
               {"machine_id":"mac","name":"mono1/w1:p2","kind":"codex","agent_status":"idle","space":" "},
               {"machine_id":"mac","name":"mono1/w1:p3","agent_status":"idle"}]}
    """#)
    #expect(agents.agents.map(\.displayName) == [
        "MindTickle Problem › orchestrator", "MindTickle Problem › Release log errors", "inbound-se-backend › Claude",
        "claude", "Codex", "w1:p3",
    ])
    #expect(agents.agents.map(\.isNamed) == [true, false, false, true, false, false])
}

private func page(_ json: String) throws -> Schemas.Transcript { try decode(json) }

@Test func aConversationGrowsJoinsResultsAndGoesBack() throws {
    var c = Conversation()
    #expect(!c.isLoaded)
    c.replace(with: try page(#"""
    {"start":500,"end":900,"items":[
      {"id":"u1","kind":"user","text":"fix it","done":false,"failed":false},
      {"id":"t1","kind":"tool","text":"Ran cargo test","tool":"Bash","done":false,"failed":false}]}
    """#))
    #expect(c.items.map(\.id) == ["u1", "t1"] && c.hasEarlier)

    // The result comes on the next page and fills in its call.
    c.append(try page(#"""
    {"start":900,"end":1000,"items":[
      {"id":"t1","kind":"tool","output":"ok","done":true,"failed":false},
      {"id":"a1","kind":"assistant","text":"Fixed.","done":false,"failed":false}]}
    """#), askedAfter: 900)
    #expect(c.items.map(\.id) == ["u1", "t1", "a1"])
    #expect(c.items[1].text == "Ran cargo test" && c.items[1].output == "ok" && c.items[1].done)
    #expect(c.end == 1000)

    // An earlier page's call meets a result that arrived before it.
    c.append(try page(#"""
    {"start":1000,"end":1100,"items":[{"id":"t0","kind":"tool","output":"done earlier","done":true,"failed":true}]}
    """#), askedAfter: 1000)
    c.prepend(try page(#"""
    {"start":0,"end":500,"items":[{"id":"t0","kind":"tool","text":"Ran make","tool":"Bash","done":false,"failed":false}]}
    """#), askedBefore: 500)
    #expect(c.items.map(\.id) == ["t0", "u1", "t1", "a1"] && !c.hasEarlier)
    #expect(c.items[0].output == "done earlier" && c.items[0].failed)

    // A page that skipped some replaces what's shown.
    c.append(try page(#"""
    {"start":5000,"end":5100,"items":[{"id":"a9","kind":"assistant","text":"Later.","done":false,"failed":false}]}
    """#), askedAfter: 1100)
    #expect(c.items.map(\.id) == ["a9"] && c.start == 5000)
}

@Test func aFreshTailRepairsAMissedMessageAndAnOldPollCannotUndoIt() throws {
    var c = Conversation()
    c.replace(with: try page(#"""
    {"start":100,"end":400,"items":[
      {"id":"first","kind":"user","text":"first","done":false,"failed":false},
      {"id":"last","kind":"assistant","text":"last","done":false,"failed":false}]}
    """#))
    c.prepend(try page(#"""
    {"start":0,"end":100,"items":[{"id":"earlier","kind":"user","text":"earlier","done":false,"failed":false}]}
    """#), askedBefore: 100)
    let latest = try page(#"""
    {"start":100,"end":500,"items":[
      {"id":"first","kind":"user","text":"first","done":false,"failed":false},
      {"id":"missed","kind":"user","text":"mid-turn","done":false,"failed":false},
      {"id":"last","kind":"assistant","text":"last","done":false,"failed":false}],
     "queued":[{"id":"q","kind":"user","text":"next","done":false,"failed":false}]}
    """#)
    c.refresh(with: latest)
    c.append(try page(#"{"start":400,"end":400,"items":[]}"#), askedAfter: 400)
    #expect(c.end == 500 && c.start == 0 && c.queued.map(\.id) == ["q"])
    #expect(c.items.map(\.id) == ["earlier", "first", "missed", "last"])
    c.refresh(with: try page(#"""
    {"start":200,"end":600,"items":[{"id":"other","kind":"user","text":"another log","done":false,"failed":false}]}
    """#))
    #expect(c.start == 200 && c.items.map(\.id) == ["other"] && c.queued.isEmpty)
}

@Test func anEarlierPageForAConversationSinceReplacedIsDropped() throws {
    var c = Conversation()
    c.replace(with: try page(#"""
    {"start":500,"end":900,"items":[{"id":"u1","kind":"user","text":"fix it","done":false,"failed":false}]}
    """#))
    // Asked for before 500; meanwhile a big skip replaced everything.
    c.append(try page(#"""
    {"start":5000,"end":5100,"items":[{"id":"a9","kind":"assistant","text":"Later.","done":false,"failed":false}]}
    """#), askedAfter: 900)
    c.prepend(try page(#"""
    {"start":0,"end":500,"items":[{"id":"u0","kind":"user","text":"earlier","done":false,"failed":false}]}
    """#), askedBefore: 500)
    #expect(c.items.map(\.id) == ["a9"] && c.start == 5000)
}

@Test func whatWaitsInTheQueueIsWhatTheLatestPageSays() throws {
    var c = Conversation()
    c.replace(with: try page(#"""
    {"start":0,"end":100,"items":[{"id":"u1","kind":"user","text":"fix it","done":false,"failed":false}],
     "queued":[{"id":"queued:90","kind":"user","text":"also run clippy","done":false,"failed":false}]}
    """#))
    #expect(c.queued.map(\.text) == ["also run clippy"])

    // An earlier page says nothing about the queue now.
    c.prepend(try page(#"{"start":0,"end":0,"items":[]}"#), askedBefore: 0)
    #expect(c.queued.count == 1)

    // Taken in: it's in the conversation and waits no more.
    c.append(try page(#"""
    {"start":100,"end":200,"items":[{"id":"q1:0","kind":"user","text":"also run clippy","done":false,"failed":false}]}
    """#), askedAfter: 100)
    #expect(c.queued.isEmpty && c.items.map(\.id) == ["u1", "q1:0"])
}

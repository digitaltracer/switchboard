import Foundation
import Observation
import SwitchboardKit
import UIKit

/// The app's state: the pairing, the live session list and what the user is doing.
@MainActor
@Observable
final class AppModel {
    enum Phase: Equatable {
        case unpaired
        /// Waiting for the admin to confirm the fingerprint in the terminal.
        case confirming(fingerprint: String)
        case paired
    }

    let keys: DeviceKeys
    let voiceKey = VoiceKey()
    @ObservationIgnored let live = LiveController()
    let build: Int
    private(set) var phase: Phase = .unpaired
    private(set) var pairing: Pairing?
    private(set) var hub: Hub?
    private(set) var sessions: [Schemas.Session] = []
    private(set) var connected = false
    /// A request has failed since the last answer; until then, not yet connected is "connecting".
    private(set) var unreachable = false
    /// The first session list and agent list have both arrived; until then home shows placeholders.
    var loaded: Bool { sessionsLoaded && agentsLoaded }
    private var sessionsLoaded = false
    /// A poll is on its way while not connected, for Try again.
    private(set) var trying = false
    /// Why the last poll failed, while `unreachable`.
    private(set) var reach: HubError.Reach = .unknown
    /// Whether this phone reaches its hub through the relay.
    var viaRelay: Bool { pairing?.relay != nil }
    var relayHost: String? { pairing?.relay?.relayURL.host() }
    private var agentsLoaded = false
    private(set) var meta: Schemas.Meta?
    var pairingError: String?
    /// A short notice over every screen, such as why a notification opened nothing new.
    var banner: String?
    /// Set from a notification tap; the sessions screen opens it.
    var openSessionId: String?
    /// Set from a `waiting` notification's tap; the sessions screen resolves and opens it.
    var openAttentionId: String?
    /// Where text in the message box that names no project goes.
    var current: Schemas.TargetView?
    /// Herdr agents Switchboard didn't start, refreshed while a list is on screen.
    private(set) var agents: [Schemas.AgentView] = []
    /// Those that ended in the last day.
    private(set) var ended: [Schemas.EndedAgent] = []
    /// The Herdr app's spaces, those with no agent too.
    private(set) var openSpaces: [Schemas.SpaceView] = []
    /// What agents did while this phone was away, until "Mark all read".
    private(set) var away: Schemas.Activity?
    /// The opt-in summary of `away`; on failure the facts stay.
    private(set) var awaySummary: String?
    private static let lastOpenedKey = "lastOpened"
    @ObservationIgnored private var awayBackdated = false

    /// Called on coming back: anything since the app was last open, if that was a while ago.
    func loadAway() async {
        guard let hub else { return }
        #if DEBUG
        // `SB_AWAY_SINCE_MIN=120` makes the app last opened that long ago, for screenshots.
        if let m = ProcessInfo.processInfo.environment["SB_AWAY_SINCE_MIN"].flatMap(Double.init), away == nil, !awayBackdated {
            awayBackdated = true
            UserDefaults.standard.set(Date().timeIntervalSince1970 - m * 60, forKey: Self.lastOpenedKey)
        }
        #endif
        let last = UserDefaults.standard.double(forKey: Self.lastOpenedKey)
        let since: Int64
        if let shown = away {
            since = shown.since
        } else if last > 0, Date().timeIntervalSince1970 - last >= AwayDigest.minAway {
            since = Int64(last * 1000)
        } else {
            return
        }
        guard let a = try? await hub.activity(since: since) else { return }
        away = a.agents.isEmpty ? nil : a
        if let away, away.summaryOn {
            if let s = try? await hub.activitySummary(since: since) { awaySummary = s }
        }
    }

    func markAwaySeen() {
        away = nil
        awaySummary = nil
        noteOpened()
    }

    /// Facts about one agent while the phone was away.
    func away(for machine: String, agent: String?, session: String?) -> Schemas.AwayAgentView? {
        away?.agents.first { ($0.sessionId != nil && $0.sessionId == session) || ($0.machineId == machine && $0.agent == agent) }
    }

    private func noteOpened() {
        UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: Self.lastOpenedKey)
    }

    /// The ship buttons kept on the hub, shared by every paired phone.
    var shipButtons: Schemas.ShipButtons?
    let pictures = Pictures()
    /// The ship skill last sent to each target, by `saidKey`, to tell how it went.
    var lastShip: [String: SentShip] = [:]

    struct SentShip: Equatable {
        let button: ShipButton
        let at: Date
    }

    func loadShipButtons() async {
        guard let hub else { return }
        if let b = try? await hub.shipButtons() { shipButtons = b }
    }
    /// Home tiles' last lines, when the hub has them.
    private(set) var tileLines: TileLines?
    private(set) var projects: [Schemas.Project] = []
    private(set) var machines: [Schemas.Machine] = []
    /// Bumped each time the app comes back to the foreground; screens restart their polls on it,
    /// since a long-poll begun before the phone slept may be on a dead connection.
    private(set) var wakes = 0
    /// False while the app isn't in the foreground; nothing is followed then.
    private(set) var active = true
    /// What this phone last said to each session or agent, by its id. Kept on the phone only:
    /// the hub doesn't store prompts.
    private(set) var said: [String: Said] = [:]
    /// The last message sent from the home screen's voice or keyboard, shown there for a while.
    var lastSent: Sent?
    private var pollTask: Task<Void, Never>?
    private var pendingPushToken: Data?
    /// The push token the hub has; resent until it does.
    private var sentPushToken: Data?

    private static let pairingKey = "pairing"
    private static let saidStore = "said"
    private static let maxSaid = 50

    struct Said: Codable, Equatable {
        let text: String
        let at: Date
    }

    struct Sent: Equatable {
        let target: Schemas.TargetView?
        let text: String
        let started: Bool
        let at: Date
    }

    /// Messages just sent to an idle or done agent, by `saidKey`, shown as "Sent" until its status moves.
    private(set) var awaiting: [String: Awaiting] = [:]

    struct Awaiting {
        let target: Schemas.TargetView
        let status: String
        let at: Date
    }

    init(keys: DeviceKeys = SecureEnclaveKeys()) {
        self.keys = keys
        build = Int(Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "") ?? 1
        if ProcessInfo.processInfo.environment["SB_RESET"] == "1" {
            forget()
        }
        if let data = UserDefaults.standard.data(forKey: Self.saidStore),
           let s = try? JSONDecoder().decode([String: Said].self, from: data) {
            said = s
        }
        if let data = UserDefaults.standard.data(forKey: Self.pairingKey),
           let p = try? JSONDecoder().decode(Pairing.self, from: data) {
            use(p)
        }
    }

    private func use(_ p: Pairing) {
        pairing = p
        hub = Hub(pairing: p, keys: keys, build: build)
        phase = .paired
        startPolling()
        live.use(hub)
        Task { await registerPush() }
        Task { await loadShipButtons() }
        Task { await pictures.load(hub) }
    }

    // Pairing.

    /// Checks the link's hub, claims the code with fresh keys, then waits for the admin's yes.
    func pair(link: PairingLink, name: String) async {
        pairingError = nil
        let open = Hub(link: link, keys: keys, build: build)
        do {
            let meta = try await open.meta()
            guard meta.hubId == link.hubId else {
                pairingError = "This code is for a different hub than the one at \(link.hubURL.host() ?? "that address")."
                return
            }
            guard meta.minClientBuild <= build else {
                pairingError = "This hub needs a newer version of the app."
                return
            }
            try keys.reset()
            let claimed = try await open.claim(code: link.code, name: name, build: build)
            // The hub's fingerprint must be the one our own keys give, or someone swapped them.
            guard try open.localFingerprint(hubId: claimed.hubId) == claimed.fingerprint else {
                pairingError = "The hub reported keys that aren't this phone's. Don't pair; tell the admin."
                return
            }
            phase = .confirming(fingerprint: claimed.fingerprint)
            var state = claimed.state
            // The code lives ten minutes; Cancel ends the wait sooner.
            let deadline = Date().addingTimeInterval(600)
            while state == "pending", Date() < deadline {
                state = try await open.pairState(deviceId: claimed.deviceId)
                if Task.isCancelled { phase = .unpaired; return }
            }
            if state == "pending" { state = "not confirmed in time" }
            guard state == "active" else {
                phase = .unpaired
                pairingError = "Pairing was \(state) at the hub. Ask for a new code."
                return
            }
            let p = Pairing(hubURL: link.hubURL, hubId: claimed.hubId, deviceId: claimed.deviceId, name: name, relay: link.relay)
            UserDefaults.standard.set(try JSONEncoder().encode(p), forKey: Self.pairingKey)
            use(p)
        } catch {
            phase = .unpaired
            if !Task.isCancelled { pairingError = error.localizedDescription }
        }
    }

    /// Forgets the hub at the user's request, first asking it to stop pushing to this phone.
    func unpair() async {
        if let hub { try? await hub.setPushToken(nil, sandbox: sandbox) }
        forget()
    }

    /// Forgets the hub and this phone's keys. The hub keeps the device until it's revoked.
    func forget() {
        pollTask?.cancel()
        let live = live
        Task {
            await live.end()
            live.use(nil)
        }
        UserDefaults.standard.removeObject(forKey: Self.pairingKey)
        UserDefaults.standard.removeObject(forKey: Self.saidStore)
        said = [:]
        lastSent = nil
        awaiting = [:]
        try? keys.reset()
        voiceKey.remove()
        pairing = nil
        hub = nil
        sessions = []
        agents = []
        ended = []
        openSpaces = []
        pictures.reset()
        projects = []
        machines = []
        current = nil
        meta = nil
        connected = false
        unreachable = false
        sessionsLoaded = false
        agentsLoaded = false
        sentPushToken = nil
        phase = .unpaired
    }

    /// What a following screen restarts on: each return to the foreground, and none while away.
    var followKey: Int? { active ? wakes : nil }

    /// The app is in the foreground again: restart every poll and resend anything still owed.
    func becameActive() {
        active = true
        guard phase == .paired else { return }
        wakes += 1
        startPolling()
        Task { await loadAway() }
        Task { await live.resend() }
    }

    /// The app left the foreground: following and the session list's long-poll stop until it comes back.
    func wentInactive() {
        active = false
        pollTask?.cancel()
        noteOpened()
    }

    /// Remembers a message this phone sent, for the session page and the home screen.
    func record(sent text: String, to target: Schemas.TargetView?, started: Bool) {
        lastSent = Sent(target: target, text: text, started: started, at: Date())
        guard let target else { return }
        let key = Self.saidKey(for: target)
        said[key] = Said(text: text, at: Date())
        if said.count > Self.maxSaid, let oldest = said.min(by: { $0.value.at < $1.value.at })?.key {
            said[oldest] = nil
        }
        UserDefaults.standard.set(try? JSONEncoder().encode(said), forKey: Self.saidStore)
        if let status = agentStatus(of: target), status == "idle" || status == "done" {
            let entry = Awaiting(target: target, status: status, at: Date())
            awaiting[key] = entry
            Task { await watch(key, entry) }
        }
    }

    private func agentStatus(of t: Schemas.TargetView) -> String? {
        if let id = t.sessionId { return sessions.first { $0.id == id }?.agentStatus }
        let name = t.agent ?? t.label
        return agents.first { $0.machineId == t.machineId && $0.name == name }?.agentStatus
    }

    /// Re-reads agents often while a message waits, since only sessions are long-polled; gives up after 15 s.
    private func watch(_ key: String, _ entry: Awaiting) async {
        let end = entry.at.addingTimeInterval(15)
        while active, Date() < end, awaiting[key]?.at == entry.at {
            if entry.target.sessionId == nil { await refreshAgents() }
            try? await Task.sleep(for: .milliseconds(1500))
        }
        if awaiting[key]?.at == entry.at { awaiting[key] = nil }
    }

    /// Drops waits whose agent has moved on from the status it had when the message went.
    private func settleAwaiting() {
        for (key, entry) in awaiting where agentStatus(of: entry.target).map({ $0 != entry.status }) ?? false {
            awaiting[key] = nil
        }
    }

    static func saidKey(for t: Schemas.TargetView) -> String {
        t.sessionId ?? "agent:\(t.machineId)/\(t.agent ?? t.label)"
    }

    /// Names the speech recognizer should expect: projects, sessions and agents, as written
    /// and as spoken.
    var vocabulary: [String] {
        var names = ["Switchboard", "Herdr", "Claude", "Codex", "worktree"]
        for p in projects { names += [p.id] + p.aliases }
        for s in sessions { names += [s.label, s.branch].compactMap { $0 } }
        for a in agents where a.isNamed { names.append(a.name.split(separator: "/").last.map(String.init) ?? a.name) }
        var seen = Set<String>()
        var out: [String] = []
        for name in names {
            let spoken = name.replacing(/[-_\/]+/, with: " ")
            for w in [name, spoken] where seen.insert(w.lowercased()).inserted { out.append(w) }
        }
        // Apple suggests no more than about 100 phrases.
        return Array(out.prefix(100))
    }

    /// With `activity`, also each agent's last line, for home's tiles.
    func refreshAgents(activity: Bool = false) async {
        guard let hub else { return }
        if activity, let m = try? await hub.machines() { machines = m }
        guard let list = try? await hub.agents(activity: activity) else { return }
        agents = list.agents
        ended = list.ended ?? []
        openSpaces = list.spaces ?? []
        agentsLoaded = true
        if activity { tileLines = TileLines(list) }
        settleAwaiting()
    }

    /// An agent Switchboard didn't start goes by a new name: what this phone keeps under the
    /// old one follows it.
    func renamed(agent old: String, to new: String, machine: String) {
        let key = { (name: String) in "agent:\(machine)/\(name)" }
        if let was = said.removeValue(forKey: key(old)) {
            said[key(new)] = was
            UserDefaults.standard.set(try? JSONEncoder().encode(said), forKey: Self.saidStore)
        }
        if let c = current, c.sessionId == nil, c.machineId == machine, c.agent == old {
            current = .agent(machine: machine, name: new)
        }
    }

    /// A session goes by a new label: text that names nothing still goes to it.
    func renamed(session s: Schemas.Session) {
        if current?.sessionId == s.id { current = .session(s) }
    }

    /// Renames from a list's long-press. A session's new label arrives with the next session list.
    func rename(_ agent: HerdrSession.Agent, to name: String, requestId: String) async throws {
        guard let hub else { return }
        switch agent {
        case .task(let s):
            _ = try await hub.renameSession(s.id, name: name)
        case .live(let a):
            let listed = try await hub.renameAgent(machine: a.machineId, agent: a.name, name: name, requestId: requestId)
            renamed(agent: a.name, to: listed, machine: a.machineId)
            await refreshAgents()
        case .ended:
            return
        }
    }

    func rename(_ space: AgentSpace, to name: String, requestId: String) async throws {
        guard let hub, let id = space.spaceId else { return }
        _ = try await hub.renameSpace(machine: space.key.machine, herdrSession: space.key.session, spaceId: id, name: name,
                                      requestId: requestId)
        await refreshAgents()
    }

    /// Every space with its agents, the Herdr app's and the Herdr terminal's alike.
    func spaces(machine: String? = nil, since: Int64?) -> [AgentSpace] {
        AgentSpace.group(sessions: sessions, agents: agents, ended: ended, open: openSpaces, machine: machine, since: since)
    }

    // The session list, long-polled: the hub answers when something newer than our revision exists.

    func startPolling() {
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            var revision: Int64?
            while !Task.isCancelled {
                guard let self, let hub = self.hub else { return }
                if !self.connected { self.trying = true }
                do {
                    if self.meta == nil { self.meta = try await hub.meta() }
                    if self.projects.isEmpty, let p = try? await hub.projects() { self.projects = p }
                    if self.machines.isEmpty, let m = try? await hub.machines() { self.machines = m }
                    let list = try await hub.sessions(after: revision)
                    self.sessions = list.sessions
                    Task { await self.live.refresh() }
                    self.settleAwaiting()
                    revision = list.revision
                    self.connected = true
                    self.unreachable = false
                    self.trying = false
                    self.sessionsLoaded = true
                    if !self.agentsLoaded { Task { await self.refreshAgents(activity: true) } }
                    if let token = self.pendingPushToken, token != self.sentPushToken {
                        await self.sendPushToken(token)
                    }
                } catch {
                    if Task.isCancelled { return }
                    self.connected = false
                    self.unreachable = true
                    self.reach = (error as? HubError)?.reach ?? .unknown
                    self.trying = false
                    if self.handleRevoked(error) { return }
                    try? await Task.sleep(for: .seconds(3))
                }
            }
        }
    }

    /// A refused token refresh means the hub no longer knows this device.
    func handleRevoked(_ error: Error) -> Bool {
        guard let e = error as? HubError, e.code == "unknown_device" else { return false }
        forget()
        pairingError = "This phone was revoked at the hub. Pair it again."
        return true
    }

    // Push.

    func registerPush() async {
        let center = UNUserNotificationCenter.current()
        guard (try? await center.requestAuthorization(options: [.alert, .sound])) == true else { return }
        UIApplication.shared.registerForRemoteNotifications()
        if let token = pendingPushToken { await sendPushToken(token) }
    }

    func receivedPushToken(_ token: Data) async {
        pendingPushToken = token
        await sendPushToken(token)
    }

    private func sendPushToken(_ token: Data) async {
        guard let hub else { return }
        if (try? await hub.setPushToken(token, sandbox: sandbox)) != nil { sentPushToken = token }
    }

    /// From how this build was signed, not Debug or Release: a Release build installed from
    /// Xcode still gets development-environment tokens.
    private var sandbox: Bool {
        let profile = Bundle.main.url(forResource: "embedded", withExtension: "mobileprovision")
            .flatMap { try? Data(contentsOf: $0) }
        #if targetEnvironment(simulator)
        return APNsEnvironment.isSandbox(profile: profile, simulator: true)
        #else
        return APNsEnvironment.isSandbox(profile: profile, simulator: false)
        #endif
    }
}

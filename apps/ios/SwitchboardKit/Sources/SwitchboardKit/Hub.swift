import Foundation
import HTTPTypes
import OpenAPIRuntime
import OpenAPIURLSession
import SwitchboardAPI

public typealias Schemas = Components.Schemas

/// An error the hub answered with, by its stable code, or a failure to reach it.
public enum HubError: Error, LocalizedError, Equatable {
    case hub(code: String, message: String, operationId: String?, sessionId: String?)
    /// No answer: the request may or may not have reached the hub.
    case unreachable(String, Reach = .unknown)
    case notPaired
    case unexpected(String)

    /// Which step from this phone to the hub failed.
    public enum Reach: Sendable, Equatable {
        /// This phone has no network.
        case offline
        /// The relay didn't answer.
        case relay
        /// The relay is up, but the hub isn't connected to it.
        case hub
        /// The hub is connected but didn't answer in time.
        case slow
        case unknown
    }

    public var reach: Reach? {
        if case .unreachable(_, let r) = self { return r }
        return nil
    }

    public var code: String? {
        if case .hub(let code, _, _, _) = self { return code }
        return nil
    }

    /// The request may have done its work; look it up by its id before calling it failed.
    public var outcomeUnknown: Bool {
        if case .unreachable = self { return true }
        return ["outcome_unknown", "reconciling"].contains(code ?? "")
    }

    public var errorDescription: String? {
        switch self {
        case .hub(_, let message, _, _): return message
        case .unreachable(let why, _): return "Can't reach the hub: \(why)"
        case .notPaired: return "This phone isn't paired."
        case .unexpected(let why): return why
        }
    }
}

/// What a paired phone remembers about its hub. Nothing here is secret; the keys are.
public struct Pairing: Codable, Equatable, Sendable {
    /// The hub's own address, or the relay's when `relay` is set.
    public var hubURL: URL
    public var hubId: String
    public var deviceId: String
    public var name: String
    /// Set when the phone reaches the hub through a relay.
    public var relay: RelayRoute?

    public init(hubURL: URL, hubId: String, deviceId: String, name: String, relay: RelayRoute? = nil) {
        self.hubURL = hubURL
        self.hubId = hubId
        self.deviceId = deviceId
        self.name = name
        self.relay = relay
    }
}

/// The QR code `switchboard admin pair-device` shows: `switchboard://pair?url=…&code=…&hub=…` for
/// a hub with its own address, or `?relay=…&k=…&s=…&code=…&hub=…` for one behind a relay.
public struct PairingLink: Equatable, Sendable {
    public var hubURL: URL
    public var code: String
    public var hubId: String
    public var relay: RelayRoute?

    public init?(_ text: String) {
        guard let c = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              c.scheme == "switchboard", c.host == "pair" else { return nil }
        let q = Dictionary((c.queryItems ?? []).compactMap { i in i.value.map { (i.name, $0) } }, uniquingKeysWith: { a, _ in a })
        guard let raw = q["relay"] ?? q["url"], let url = URL(string: raw)?.withoutTrailingSlash, let scheme = url.scheme,
              ["https", "http"].contains(scheme), let code = q["code"], !code.isEmpty,
              let hub = q["hub"], !hub.isEmpty else { return nil }
        if q["relay"] != nil {
            guard let k = q["k"], let s = q["s"], let route = RelayRoute(relayURL: url, hubKey: k, signKey: s) else { return nil }
            relay = route
        }
        hubURL = url
        self.code = code
        hubId = hub
    }
}

extension URL {
    /// The generated client appends `/app/v1/…`, so a base URL ending in `/` would give `//app`.
    var withoutTrailingSlash: URL {
        var s = absoluteString
        while s.hasSuffix("/") { s.removeLast() }
        return URL(string: s) ?? self
    }
}

/// Operations that work without a device token.
private let openOperations: Set<String> = ["get_meta", "pair", "pair_status", "token_challenge", "issue_token"]

/// Turns the hub's JSON errors into `HubError` and adds the build header, before the
/// generated client looks at the response.
struct HubMiddleware: ClientMiddleware {
    let build: Int
    let tokens: TokenSource?

    func intercept(
        _ request: HTTPRequest,
        body: HTTPBody?,
        baseURL: URL,
        operationID: String,
        next: @Sendable (HTTPRequest, HTTPBody?, URL) async throws -> (HTTPResponse, HTTPBody?)
    ) async throws -> (HTTPResponse, HTTPBody?) {
        var request = request
        request.headerFields[HTTPField.Name("x-switchboard-build")!] = String(build)
        let authed = !openOperations.contains(operationID)
        if authed {
            guard let tokens else { throw HubError.notPaired }
            request.headerFields[.authorization] = "Bearer \(try await tokens.token())"
        }
        var (response, responseBody) = try await next(request, body, baseURL)
        if authed, response.status.code == 401, let tokens {
            // An expired or revoked token: try once with a fresh one.
            request.headerFields[.authorization] = "Bearer \(try await tokens.token(forceRefresh: true))"
            (response, responseBody) = try await next(request, body, baseURL)
        }
        guard response.status.code >= 400 else { return (response, responseBody) }
        var data = Data()
        if let responseBody { data = try await Data(collecting: responseBody, upTo: 1 << 20) }
        let decoded = try? JSONDecoder().decode(Schemas.ApiError.self, from: data)
        throw HubError.hub(
            code: decoded?.error.code ?? "http_\(response.status.code)",
            message: decoded?.error.message ?? "The hub answered \(response.status.code).",
            operationId: decoded?.error.operationId,
            sessionId: decoded?.error.sessionId
        )
    }
}

/// Short-lived access tokens, refreshed by signing a challenge with the auth key.
actor TokenSource {
    private let client: Client
    private let deviceId: String
    private let keys: DeviceKeys
    private var current: (token: String, expiresAt: Int64)?

    init(client: Client, deviceId: String, keys: DeviceKeys) {
        self.client = client
        self.deviceId = deviceId
        self.keys = keys
    }

    func token(forceRefresh: Bool = false) async throws -> String {
        let soon = Int64(Date().timeIntervalSince1970 * 1000) + 60_000
        if !forceRefresh, let c = current, c.expiresAt > soon { return c.token }
        let ch = try await Hub.unwrap { try await client.tokenChallenge(body: .json(.init(deviceId: deviceId))).ok.body.json }
        let message = SignedMessage.token(hub: ch.hubId, device: deviceId, nonce: ch.nonce, expiresAt: ch.expiresAt)
        let signature = try await keys.sign(message, with: .auth, reason: "Sign in to Switchboard")
        let t = try await Hub.unwrap {
            try await client.issueToken(body: .json(.init(
                deviceId: deviceId, nonce: ch.nonce, signature: signature.base64URL, messageVersion: SignedMessage.version
            ))).ok.body.json
        }
        current = (t.accessToken, t.expiresAt)
        return t.accessToken
    }
}

/// The app's view of one hub. Every call re-checks with the hub; nothing is trusted from a push.
public final class Hub: Sendable {
    public let pairing: Pairing?
    public let baseURL: URL
    private let client: Client
    private let keys: DeviceKeys

    /// A hub the phone hasn't paired with yet: only meta and pairing calls work.
    public convenience init(url: URL, keys: DeviceKeys, build: Int, transport: any ClientTransport = Hub.directTransport()) {
        self.init(url: url, pairing: nil, keys: keys, build: build, transport: transport)
    }

    /// The hub a pairing link names, directly or through its relay.
    public convenience init(link: PairingLink, keys: DeviceKeys, build: Int) {
        self.init(url: link.hubURL, pairing: nil, keys: keys, build: build, transport: Self.transport(link.relay))
    }

    public convenience init(pairing: Pairing, keys: DeviceKeys, build: Int, transport: (any ClientTransport)? = nil) {
        self.init(url: pairing.hubURL, pairing: pairing, keys: keys, build: build, transport: transport ?? Self.transport(pairing.relay))
    }

    static func transport(_ relay: RelayRoute?) -> any ClientTransport {
        relay.map { RelayTransport(route: $0) } ?? directTransport()
    }

    /// Long-polls answer within 25 s, so a request silent for 40 s is on a dead connection.
    public static func directTransport() -> any ClientTransport {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 40
        return URLSessionTransport(configuration: .init(session: URLSession(configuration: config)))
    }

    private init(url: URL, pairing: Pairing?, keys: DeviceKeys, build: Int, transport: any ClientTransport) {
        let url = url.withoutTrailingSlash
        self.pairing = pairing
        self.baseURL = url
        self.keys = keys
        let open = Client(serverURL: url, transport: transport, middlewares: [HubMiddleware(build: build, tokens: nil)])
        let tokens = pairing.map { TokenSource(client: open, deviceId: $0.deviceId, keys: keys) }
        client = Client(serverURL: url, transport: transport, middlewares: [HubMiddleware(build: build, tokens: tokens)])
    }

    /// Runs a generated call, surfacing the hub's own error instead of the client's wrapper.
    static func unwrap<T: Sendable>(_ call: @Sendable () async throws -> T) async throws -> T {
        do {
            return try await call()
        } catch let e as ClientError {
            if let hub = e.underlyingError as? HubError { throw hub }
            // No HTTP response at all: the request may or may not have reached the hub.
            if e.response == nil {
                let offline: [URLError.Code] = [.notConnectedToInternet, .dataNotAllowed, .internationalRoamingOff]
                let reach: HubError.Reach = (e.underlyingError as? URLError).map { offline.contains($0.code) } == true ? .offline : .unknown
                throw HubError.unreachable(e.underlyingError.localizedDescription, reach)
            }
            throw HubError.unexpected(String(describing: e.underlyingError))
        }
    }

    // Pairing.

    public func meta() async throws -> Schemas.Meta {
        try await Self.unwrap { try await client.getMeta().ok.body.json }
    }

    /// Claims the code with this phone's public keys. Show the returned fingerprint.
    public func claim(code: String, name: String, build: Int) async throws -> Schemas.PairResponse {
        let auth = try keys.publicKey(.auth).base64URL
        let approval = try keys.publicKey(.approval).base64URL
        return try await Self.unwrap {
            try await client.pair(body: .json(.init(
                code: code, name: name, authKey: auth, approvalKey: approval, clientBuild: Int64(build)
            ))).ok.body.json
        }
    }

    /// Waits up to 25 s for the admin to confirm; returns the device's state.
    public func pairState(deviceId: String) async throws -> String {
        try await Self.unwrap {
            try await client.pairStatus(path: .init(deviceId: deviceId), query: .init(waitMs: 25_000)).ok.body.json.state
        }
    }

    /// The fingerprint this phone's keys give for `hubId`, to compare with the hub's.
    public func localFingerprint(hubId: String) throws -> String {
        pairingFingerprint(hubId: hubId, authKey: try keys.publicKey(.auth).base64URL, approvalKey: try keys.publicKey(.approval).base64URL)
    }

    // Sessions.

    public func projects() async throws -> [Schemas.Project] {
        try await Self.unwrap { try await client.listProjects().ok.body.json }
    }

    public func machines() async throws -> [Schemas.Machine] {
        try await Self.unwrap { try await client.listMachines().ok.body.json }
    }

    /// With `after`, waits up to `waitMs` for a list newer than that revision.
    public func sessions(after: Int64? = nil, waitMs: Int64 = 25_000) async throws -> Schemas.Sessions {
        try await Self.unwrap {
            try await client.listSessions(query: .init(afterRevision: after, waitMs: after == nil ? nil : waitMs)).ok.body.json
        }
    }

    public func session(_ id: String, after: Int64? = nil, waitMs: Int64 = 25_000) async throws -> Schemas.Session {
        try await Self.unwrap {
            try await client.getSession(path: .init(id: id), query: .init(afterRevision: after, waitMs: after == nil ? nil : waitMs)).ok.body.json
        }
    }

    /// The agent's terminal: the last `lines`, or with `visible` only the screen as it is now.
    /// Only a visible read leaves the agent's terminal still on its machine.
    /// With `visible` and `ansi`, the screen comes with its colours too, when the hub can send them.
    public func output(_ id: String, lines: Int = 80, visible: Bool = false, ansi: Bool = false) async throws -> Schemas.Output {
        try await Self.unwrap {
            try await client.getOutput(path: .init(id: id), query: .init(lines: Int32(lines), visible: visible, ansi: ansi)).ok.body.json
        }
    }

    /// A page of the session's conversation from its agent's own log: the latest, the part after
    /// an earlier page's `end`, or the part before its `start`. With `after` and `waitMs`, the hub
    /// waits up to that long for the conversation to go on.
    public func transcript(_ id: String, after: Int64? = nil, before: Int64? = nil, waitMs: Int64? = nil) async throws -> Schemas.Transcript {
        try await Self.unwrap {
            try await client.getTranscript(path: .init(id: id), query: .init(after: after, before: before, waitMs: waitMs)).ok.body.json
        }
    }

    /// As `transcript`, for an agent Switchboard didn't start.
    public func agentTranscript(machine: String, agent: String, after: Int64? = nil, before: Int64? = nil, waitMs: Int64? = nil) async throws -> Schemas.Transcript {
        try await Self.unwrap {
            try await client.getAgentTranscript(query: .init(machineId: machine, agent: agent, after: after, before: before, waitMs: waitMs)).ok.body.json
        }
    }

    /// Files the session changed since it started, committed or not.
    public func changes(_ id: String) async throws -> Schemas.Changes {
        try await Self.unwrap { try await client.getChanges(path: .init(id: id)).ok.body.json }
    }

    /// A page of one changed file's diff, from hunk `from`.
    public func diff(_ id: String, path: String, from: Int = 0) async throws -> Schemas.FileDiffView {
        try await Self.unwrap { try await client.getDiff(path: .init(id: id), query: .init(path: path, from: Int32(from))).ok.body.json }
    }

    /// `backend` is `hc` or `herdr`; nil leaves it to the machine's runner. `spaceId` is a Herdr
    /// app space for its tab to open in, instead of a new space. `place` is the folder it works in.
    public func start(project: String, prompt: String, machine: String?, agent: String?, notify: Bool, requestId: String,
                      backend: String? = nil, spaceId: String? = nil,
                      place: StartPlace = .project) async throws -> Schemas.StartResponse {
        let (folder, worktree): (String?, String?) = switch place {
        case .project: (nil, nil)
        case .folder(let path): (path, nil)
        case .worktree(let name): (nil, name)
        }
        return try await Self.unwrap {
            try await client.startSession(body: .json(.init(
                projectId: project, prompt: prompt, machineId: machine, agent: agent, notify: notify, requestId: requestId,
                backend: backend, spaceId: spaceId, folder: folder, worktree: worktree
            ))).ok.body.json
        }
    }

    // Renames. Each answers with the name as it is now listed.

    public func renameSession(_ id: String, name: String) async throws -> String {
        try await Self.unwrap {
            try await client.renameSession(path: .init(id: id), body: .json(.init(name: name))).ok.body.json.name
        }
    }

    /// An agent Switchboard didn't start, by its name as listed.
    public func renameAgent(machine: String, agent: String, name: String, requestId: String) async throws -> String {
        try await Self.unwrap {
            try await client.renameAgent(body: .json(.init(machineId: machine, agent: agent, name: name, requestId: requestId)))
                .ok.body.json.name
        }
    }

    /// Closes an agent Switchboard didn't start, in the Herdr app: its pane closes. Its worktree
    /// and branch stay.
    public func closeAgent(machine: String, agent: String, requestId: String) async throws {
        _ = try await Self.unwrap {
            try await client.closeAgent(body: .json(.init(machineId: machine, agent: agent, requestId: requestId))).ok.body.json
        }
    }

    /// A Herdr app space or a Herdr workspace, by the id its agents list.
    public func renameSpace(machine: String, herdrSession: String?, spaceId: String, name: String, requestId: String) async throws -> String {
        try await Self.unwrap {
            try await client.renameSpace(body: .json(.init(
                machineId: machine, herdrSession: herdrSession, spaceId: spaceId, name: name, requestId: requestId
            ))).ok.body.json.name
        }
    }

    /// Where a new session on `machine` opens, and which backends can take one now.
    public func startOptions(machine: String) async throws -> Schemas.StartOptions {
        try await Self.unwrap { try await client.getStartOptions(path: .init(id: machine)).ok.body.json }
    }

    public func operation(_ requestId: String) async throws -> Schemas.OperationStatus {
        try await Self.unwrap { try await client.getOperation(path: .init(requestId: requestId)).ok.body.json }
    }

    public func prompt(_ id: String, text: String, requestId: String) async throws -> Schemas.PromptResponse {
        try await Self.unwrap {
            try await client.promptSession(path: .init(id: id), body: .json(.init(text: text, requestId: requestId))).ok.body.json
        }
    }

    public func stop(_ id: String) async throws -> Schemas.StopResponse {
        try await Self.unwrap {
            try await client.stopSession(path: .init(id: id), body: .json(.init(removeWorktreeIfClean: false))).ok.body.json
        }
    }

    /// Stops the session if it's running, removes its worktree only if clean and merged, and
    /// deletes its Herdr session. The branch is kept.
    public func delete(_ id: String) async throws -> Schemas.DeleteResponse {
        try await Self.unwrap { try await client.deleteSession(path: .init(id: id)).ok.body.json }
    }

    public func mute(_ id: String, muted: Bool) async throws -> Schemas.MuteResponse {
        try await Self.unwrap { try await client.muteSession(path: .init(id: id), body: .json(.init(muted: muted))).ok.body.json }
    }

    // One message box: the hub decides between a new session and an existing one.

    /// Routes `text`. `current` is where text that names no project goes; `projectId` or
    /// `target` answers the hub's question from a previous call with the same `requestId`.
    public func message(
        _ text: String, requestId: String, current: Schemas.TargetView?,
        projectId: String? = nil, target: Schemas.TargetView? = nil, images: [String] = []
    ) async throws -> Schemas.MessageResponse {
        try await Self.unwrap {
            try await client.postMessage(body: .json(.init(
                text: text, requestId: requestId, current: current?.ref, projectId: projectId, target: target?.ref,
                images: images.isEmpty ? nil : images
            ))).ok.body.json
        }
    }

    /// Keeps a picture on an agent's machine for a message's `images`, and returns its name there.
    public func putImage(_ data: Data, machine: String) async throws -> String {
        try await Self.unwrap {
            try await client.putImage(path: .init(id: machine), body: .json(.init(data: data.base64EncodedString()))).ok.body.json.name
        }
    }

    /// Where `message` would send `text`, without starting or sending anything.
    public func preview(_ text: String, current: Schemas.TargetView?) async throws -> Schemas.MessagePreview {
        try await Self.unwrap {
            try await client.previewMessage(body: .json(.init(text: text, current: current?.ref))).ok.body.json
        }
    }

    /// Named Herdr agents Switchboard didn't start.
    /// The skills and commands a session's agent can run, for the `/` picker.
    public func skills(_ id: String) async throws -> [Schemas.Skill] {
        try await Self.unwrap { try await client.getSkills(path: .init(id: id)).ok.body.json.skills }
    }

    public func agentSkills(machine: String, agent: String) async throws -> [Schemas.Skill] {
        try await Self.unwrap { try await client.getAgentSkills(query: .init(machineId: machine, agent: agent)).ok.body.json.skills }
    }

    /// Running agents Switchboard didn't start, and those that ended in the last day.
    /// With `activity`, each agent's last line too, from hubs that have it.
    public func agents(activity: Bool = false) async throws -> Schemas.Agents {
        try await Self.unwrap {
            try await client.listAgents(query: .init(activity: activity ? true : nil)).ok.body.json
        }
    }

    public func agentOutput(machine: String, agent: String, lines: Int = 80, visible: Bool = false, ansi: Bool = false) async throws -> Schemas.Output {
        try await Self.unwrap {
            try await client.getAgentOutput(query: .init(machineId: machine, agent: agent, lines: Int32(lines), visible: visible, ansi: ansi)).ok.body.json
        }
    }

    // Approvals.

    public func deny(_ approvalId: String, requestId: String) async throws -> Schemas.DecisionResponse {
        try await Self.unwrap {
            try await client.decideApproval(path: .init(id: approvalId), body: .json(.init(decision: .deny, requestId: requestId))).ok.body.json
        }
    }

    /// Signs a fresh challenge with the approval key, which asks for Face ID or the passcode.
    public func approve(_ approvalId: String, reason: String, requestId: String) async throws -> Schemas.DecisionResponse {
        guard let pairing else { throw HubError.notPaired }
        let ch = try await Self.unwrap { try await client.approvalChallenge(path: .init(id: approvalId)).ok.body.json }
        let message = SignedMessage.approval(hub: ch.hubId, device: pairing.deviceId, approval: approvalId, nonce: ch.nonce, expiresAt: ch.expiresAt)
        let signature = try await keys.sign(message, with: .approval, reason: reason)
        return try await Self.unwrap {
            try await client.decideApproval(path: .init(id: approvalId), body: .json(.init(
                decision: .allow, nonce: ch.nonce, signature: signature.base64URL, messageVersion: SignedMessage.version, requestId: requestId
            ))).ok.body.json
        }
    }

    /// Answers a question with the chosen option ids, or approves a plan, signed with the
    /// approval key over the answer message.
    public func answer(
        _ approval: Schemas.Approval, choices: [String], reason: String, requestId: String
    ) async throws -> Schemas.DecisionResponse {
        guard let pairing else { throw HubError.notPaired }
        let ch = try await Self.unwrap { try await client.approvalChallenge(path: .init(id: approval.id)).ok.body.json }
        // In the order of `choices`, as the hub reads them.
        let byId = Dictionary(approval.questionOptions.flatMap(\.options).map { ($0.id, $0.label) }, uniquingKeysWith: { a, _ in a })
        let labels = approval.kind == "plan" ? ["Approve"] : choices.compactMap { byId[$0] }
        let option = approval.kind == "plan" ? "allow" : choices.joined(separator: ",")
        let message = SignedMessage.answer(
            hub: ch.hubId, device: pairing.deviceId, target: "approval:\(approval.id)", occurrence: approval.id,
            option: option, label: SignedMessage.labelSHA256(labels), request: requestId, nonce: ch.nonce, expiresAt: ch.expiresAt
        )
        let signature = try await keys.sign(message, with: .approval, reason: reason)
        return try await Self.unwrap {
            try await client.decideApproval(path: .init(id: approval.id), body: .json(.init(
                decision: .allow, nonce: ch.nonce, signature: signature.base64URL, messageVersion: SignedMessage.answerVersion,
                requestId: requestId, choices: approval.kind == "plan" ? nil : choices
            ))).ok.body.json
        }
    }

    // Dialogs on an agent's screen.

    /// The dialog on any agent's screen; nil when none is recognised.
    /// What the agent's screen shows: a dialog with options, or whether it waits on something else.
    public func dialog(machine: String, agent: String) async throws -> Schemas.AgentDialog {
        try await Self.unwrap { try await client.getAgentDialog(query: .init(machineId: machine, agent: agent)).ok.body.json }
    }

    /// Picks one offered option. The deny is sent unsigned, and so is one question of a group,
    /// which submits nothing; any other option is signed with the approval key, which asks for
    /// Face ID or the passcode.
    public func answer(
        machine: String, agent: String, dialog: Schemas.Dialog, option: Schemas.DialogOption, reason: String, requestId: String
    ) async throws -> Schemas.DialogAnswerResponse {
        var body = Schemas.DialogAnswerRequest(
            machineId: machine, agent: agent, occurrenceId: dialog.occurrenceId, optionId: option.id,
            labelSha256: option.labelSha256, requestId: requestId
        )
        if !option.isDeny && option.provisional != true {
            guard let pairing else { throw HubError.notPaired }
            let ch = try await Self.unwrap {
                try await client.dialogChallenge(body: .json(.init(machineId: machine, agent: agent, occurrenceId: dialog.occurrenceId))).ok.body.json
            }
            let message = SignedMessage.answer(
                hub: ch.hubId, device: pairing.deviceId, target: ch.target, occurrence: dialog.occurrenceId,
                option: option.id, label: option.labelSha256, request: requestId, nonce: ch.nonce, expiresAt: ch.expiresAt
            )
            let signature = try await keys.sign(message, with: .approval, reason: reason)
            body.nonce = ch.nonce
            body.signature = signature.base64URL
            body.messageVersion = SignedMessage.answerVersion
        }
        let request = body
        return try await Self.unwrap { try await client.answerDialog(body: .json(request)).ok.body.json }
    }

    /// Shows the previous question of a group again, and returns it when the hub sends it. It
    /// submits nothing, so it is sent unsigned.
    public func back(machine: String, agent: String, dialog: Schemas.Dialog) async throws -> Schemas.Dialog? {
        try await Self.unwrap {
            try await client.dialogBack(body: .json(.init(machineId: machine, agent: agent, occurrenceId: dialog.occurrenceId))).ok.body.json
        }.dialog
    }

    /// What a `waiting` push names, if it still shows.
    public func attention(_ id: String) async throws -> Schemas.Attention {
        try await Self.unwrap { try await client.getAttention(path: .init(id: id)).ok.body.json }
    }

    // Devices.

    public func devices() async throws -> [Schemas.Device] {
        try await Self.unwrap { try await client.listDevices().ok.body.json }
    }

    public func revoke(_ deviceId: String) async throws {
        _ = try await Self.unwrap { try await client.revokeDevice(path: .init(id: deviceId)).noContent }
    }

    /// Registers this phone's lock-screen card: the key boards are sealed to, and its push tokens.
    public func setLive(key: Data, startToken: Data?, activityToken: Data?, startedAt: Date?, mode: LiveShowMode) async throws {
        let hex = { (d: Data?) in d.map { $0.map { String(format: "%02x", $0) }.joined() } }
        let (start, activity) = (hex(startToken), hex(activityToken))
        _ = try await Self.unwrap {
            try await client.setLive(body: .json(.init(
                liveKey: key.base64URL, startToken: start, activityToken: activity,
                activityStartedAt: startedAt.map { Int64($0.timeIntervalSince1970) },
                mode: mode == .always ? .always : .working
            ))).noContent
        }
    }

    public func clearLive() async throws {
        _ = try await Self.unwrap { try await client.clearLive().noContent }
    }

    /// What agents did since `since` (Unix ms).
    public func activity(since: Int64) async throws -> Schemas.Activity {
        try await Self.unwrap { try await client.getActivity(query: .init(since: since)).ok.body.json }
    }

    public func activitySummary(since: Int64) async throws -> String {
        try await Self.unwrap { try await client.postActivitySummary(body: .json(.init(since: since))).ok.body.json }.summary
    }

    public func awaySettings() async throws -> Schemas.AwaySettingsView {
        try await Self.unwrap { try await client.getAwaySettings().ok.body.json }
    }

    public func setAwaySettings(_ s: Schemas.AwaySettingsView) async throws {
        _ = try await Self.unwrap { try await client.setAwaySettings(body: .json(s)).noContent }
    }

    /// Whether this hub's phones show pictures from agents.
    public func imagesOn() async throws -> Bool {
        try await Self.unwrap { try await client.getImageSettings().ok.body.json.on }
    }

    public func setImagesOn(_ on: Bool) async throws {
        _ = try await Self.unwrap { try await client.setImageSettings(body: .json(.init(on: on))).noContent }
    }

    /// One picture of a conversation. It isn't masked; keep it in memory only.
    public func image(_ source: ConversationSource, id: String) async throws -> Data {
        let view = try await Self.unwrap {
            switch source {
            case .session(let session):
                try await client.getSessionImage(path: .init(id: session), query: .init(image: id)).ok.body.json
            case .agent(let machine, let name):
                try await client.getAgentImage(query: .init(machineId: machine, agent: name, image: id)).ok.body.json
            }
        }
        guard let data = Data(base64Encoded: view.data) else { throw HubError.unexpected("the picture came damaged") }
        return data
    }

    /// Where worktrees made from now on go.
    public func worktreeSettings() async throws -> Schemas.WorktreeSettingsView {
        try await Self.unwrap { try await client.getWorktreeSettings().ok.body.json }
    }

    public func setWorktreeSettings(_ s: Schemas.WorktreeSettingsView) async throws {
        _ = try await Self.unwrap { try await client.setWorktreeSettings(body: .json(s)).noContent }
    }

    public func shipButtons() async throws -> Schemas.ShipButtons {
        try await Self.unwrap { try await client.getShipButtons().ok.body.json }
    }

    /// Replaces one scope's buttons: `*` for all projects, or a project id.
    public func setShipButtons(scope: String, _ buttons: [ShipButton]) async throws {
        _ = try await Self.unwrap {
            try await client.setShipButtons(body: .json(.init(scope: scope, buttons: buttons.map(\.view)))).noContent
        }
    }

    /// What the lock-screen card shows.
    public func live() async throws -> LiveBoard {
        let v = try await Self.unwrap { try await client.getLive().ok.body.json }
        return LiveBoard(v)
    }

    public func setPushToken(_ token: Data?, sandbox: Bool) async throws {
        let hex = token.map { $0.map { String(format: "%02x", $0) }.joined() }
        _ = try await Self.unwrap {
            try await client.setPushToken(body: .json(.init(token: hex, environment: sandbox ? .sandbox : .production))).noContent
        }
    }
}

extension LiveBoard {
    public init(_ v: Schemas.LiveBoardView) {
        self.init(
            at: Date(timeIntervalSince1970: TimeInterval(v.at)),
            waiting: v.waiting.map { .init(name: $0.name, space: $0.space, since: Date(timeIntervalSince1970: TimeInterval($0.since)), error: $0.error) },
            more: Int(v.more), running: v.running, runningMore: Int(v.runningMore), idle: Int(v.idle),
            finished: v.finished, finishedAt: v.finishedAt.map { Date(timeIntervalSince1970: TimeInterval($0)) }
        )
    }
}

extension Schemas.AgentView {
    /// `<space> › <agent>`, as Herdr shows it, e.g. `MindTickle Problem › orchestrator`. A space
    /// labelled only with a number, Herdr's default, is left out.
    public var displayName: String {
        let space = space?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let numbered = space.allSatisfy { $0.isASCII && $0.isNumber }
        return numbered ? agentLabel : "\(space) › \(agentLabel)"
    }

    /// Its Herdr name without the session; with none, its terminal title, then its kind, then its pane.
    /// In the Herdr app, its own name, without the address added when another space shares it.
    public var agentLabel: String {
        if let own = ownName?.trimmingCharacters(in: .whitespacesAndNewlines), !own.isEmpty { return own }
        let last = name.split(separator: "/").last.map(String.init) ?? name
        if isNamed { return last }
        if let title = shownTitle { return title }
        return kind.map { $0.prefix(1).uppercased() + $0.dropFirst() } ?? last
    }

    /// Whether it has a Herdr name, rather than going by its pane.
    public var isNamed: Bool { !(name.split(separator: "/").last ?? "").contains(":") }

    /// Its terminal title, when it says anything.
    public var shownTitle: String? {
        title.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.flatMap { $0.isEmpty ? nil : $0 }
    }
}

extension Schemas.TargetView {
    public static func session(_ s: Schemas.Session) -> Self {
        .init(kind: "session", sessionId: s.id, machineId: s.machineId, agent: s.agentName, label: s.label)
    }

    public static func agent(machine: String, name: String, label: String? = nil) -> Self {
        .init(kind: "agent", machineId: machine, agent: name, label: label ?? name)
    }

    /// What a request names this by.
    public var ref: Schemas.TargetRef {
        .init(sessionId: sessionId, machineId: kind == "agent" ? machineId : nil, agent: kind == "agent" ? agent : nil)
    }
}

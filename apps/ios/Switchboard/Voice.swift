import AVFoundation
import Network
import Observation
import Speech
import SwitchboardKit
import UIKit

/// Voice mode: listen, then review where the words go before they're sent. With no OpenAI key,
/// speech is transcribed on the phone. With one, recordings go straight to OpenAI, along with the
/// expected names. Either way, only the text ever reaches the hub.
@MainActor
@Observable
final class Voice {
    enum Phase: Equatable {
        case idle
        case listening
        /// A cloud recording is uploading; nothing else can happen but Cancel.
        case transcribing
        /// The text is in the review sheet, typed or heard.
        case review
    }

    private(set) var phase: Phase = .idle
    /// Who the words are for; nil lets the hub decide.
    private(set) var context: Schemas.TargetView?
    /// Pictures to go with the words, ready to send.
    var pictures: [OutgoingPicture] = []
    /// The review opens with the photo picker up.
    var picking = false
    /// Text kept from before this listen, plus everything finished.
    var text = ""
    /// What the recognizer hears now, not yet part of `text`.
    private(set) var heard = ""
    /// Loudness, 0 to 1, smoothed.
    private(set) var level: Float = 0
    /// When listening last started or stopped, for the glow's sweep.
    private(set) var changedAt = Date()
    private(set) var squeeze = false
    var error: String?
    /// Why this listen stayed on the phone even though a key is saved.
    private(set) var notice: String?
    /// Names to expect, from the app model.
    var vocabulary: [String] = []
    /// This listen is recording for OpenAI.
    private(set) var cloud = false
    /// A failed recording can be sent again.
    private(set) var canRetry = false
    /// Send waits for a Retry to come back.
    private(set) var retrying = false
    /// The words go into New session's prompt, not to review and send.
    private(set) var dictating = false

    private var listener: Listener?
    private var lastHeard = Date()
    private var silence: Task<Void, Never>?

    private let key: VoiceKey
    private let store = RecordingStore(directory: FileManager.default.temporaryDirectory.appending(path: "voice-recordings"))
    private let recording = RecordingLifecycle()
    private let scripted = ProcessInfo.processInfo.environment["SB_FAKE_TRANSCRIBE"].map { ScriptedTranscriber(script: $0) }
    private let network = NWPathMonitor()
    private var online = true
    /// OpenAI refused the key; cloud mode rests until it's replaced or the app relaunches.
    private var keyRejected = false
    private var recorder: CloudRecording?
    private var recordingFile: URL?
    private var transport: TranscriptionTransport?
    private var gate = SpeechGate()
    private var expiry: Task<Void, Never>?

    init(key: VoiceKey) {
        self.key = key
        store.sweep()
        key.changed = { [weak self] removed in
            guard let self else { return }
            keyRejected = false
            // A listen under way would otherwise still upload with the removed key.
            if removed { if cloud { cancel() } else { dropRecording() } }
        }
        network.pathUpdateHandler = { [weak self] path in
            let online = path.status == .satisfied
            Task { @MainActor in self?.online = online }
        }
        network.start(queue: .global(qos: .utility))
    }

    /// Fills New session's prompt by voice, after what's typed there already. Nothing is sent.
    func dictate(after typed: String) {
        guard phase != .listening, phase != .transcribing else { return }
        text = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        listen(to: nil, keepText: true)
        dictating = true
    }

    func listen(to context: Schemas.TargetView?, keepText: Bool = false) {
        guard phase != .listening, phase != .transcribing else { return }
        dictating = false
        dropRecording()
        notice = nil
        self.context = context
        if !keepText { text = ""; pictures = [] }
        heard = ""
        error = nil
        level = 0
        phase = .listening
        changedAt = Date()
        UIImpactFeedbackGenerator(style: .medium).impactOccurred()
        squeeze = true
        Task { try? await Task.sleep(for: .milliseconds(170)); squeeze = false }
        if let transport = cloudTransport() {
            startCloud(transport)
            return
        }
        let listener: Listener = ProcessInfo.processInfo.environment["SB_FAKE_VOICE"].map { ScriptedListener(text: $0) }
            ?? OnDeviceListener(vocabulary: vocabulary)
        self.listener = listener
        lastHeard = Date()
        Task {
            do {
                try await listener.start(
                    heard: { words in
                        guard self.phase == .listening else { return }
                        if words != self.heard { self.lastHeard = Date() }
                        self.heard = words
                    },
                    level: { l in
                        self.level = self.level * 0.6 + l * 0.4
                    }
                )
            } catch {
                guard phase == .listening else { return }
                self.error = error.localizedDescription
                stop()
            }
        }
        // Like Siri, a pause after speaking ends the listen.
        silence = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, self.phase == .listening else { return }
                let quiet = Date().timeIntervalSince(self.lastHeard)
                if quiet > (self.heard.isEmpty ? SpeechGate.noSpeech : SpeechGate.quietAfterSpeech) { self.stop(); return }
            }
        }
    }

    /// Ends the listen; what was heard goes to review, or nothing happens if nothing was.
    func stop() {
        guard phase == .listening else { return }
        if cloud {
            endCloudListen(upload: true)
            return
        }
        silence?.cancel()
        listener?.stop()
        listener = nil
        let joined = [text, heard].filter { !$0.isEmpty }.joined(separator: " ")
        text = joined.trimmingCharacters(in: .whitespacesAndNewlines)
        heard = ""
        level = 0
        changedAt = Date()
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        phase = text.isEmpty && error == nil ? .idle : .review
    }

    /// Stops listening and opens the review with whatever was heard, even nothing.
    func typeInstead() {
        if cloud { endCloudListen(upload: false) } else { stop() }
        phase = .review
    }

    func type(to context: Schemas.TargetView?, picking: Bool = false) {
        cancel()
        self.context = context
        self.picking = picking
        phase = .review
    }

    func cancel() {
        silence?.cancel()
        listener?.stop()
        listener = nil
        stopRecorder()
        dropRecording()
        cloud = false
        notice = nil
        dictating = false
        if phase == .listening { changedAt = Date() }
        phase = .idle
        text = ""
        pictures = []
        heard = ""
        level = 0
    }

    /// The review sheet was dismissed or its message went out.
    func finish() {
        dropRecording()
        notice = nil
        dictating = false
        phase = .idle
        text = ""
        pictures = []
        error = nil
    }

    /// Sends the kept recording again, only because the owner tapped Retry.
    func retry() {
        guard phase == .review, canRetry || retrying else { return }
        error = nil
        canRetry = false
        retrying = true
        Task { settle(await recording.retry()) }
    }

    /// An upload can't finish from the background, so it stops and waits for Retry.
    func wentToBackground() {
        guard phase == .transcribing || retrying else { return }
        recording.interrupt()
        error = TranscriptionError.interrupted.message
        retrying = false
        cloud = false
        watchExpiry()
        phase = .review
    }

    func cameToForeground() {
        if recording.expireIfDue() { expired() }
    }

    // Cloud mode.

    /// Cloud with a usable key and a network path; anything else stays on the phone.
    private func cloudTransport() -> TranscriptionTransport? {
        if let scripted { return scripted }
        if ProcessInfo.processInfo.environment["SB_FAKE_VOICE"] != nil { return nil }
        guard let saved = key.read() else { return nil }
        if keyRejected {
            notice = "OpenAI won't accept this phone's key, so speech stays on this phone until you replace it."
            return nil
        }
        guard online else {
            notice = "You're offline, so speech stays on this phone for now."
            return nil
        }
        return TranscriptionClient(key: saved)
    }

    private func startCloud(_ transport: TranscriptionTransport) {
        cloud = true
        gate = SpeechGate()
        let recorder: CloudRecording = scripted == nil ? CloudRecorder() : ScriptedRecorder()
        self.recorder = recorder
        self.transport = transport
        do {
            recordingFile = try store.newFile()
        } catch {
            self.error = VoiceError.notRecording.localizedDescription
            endCloudListen(upload: false)
            return
        }
        guard let file = recordingFile else { return }
        Task {
            do {
                try await recorder.start(to: file) { [weak self] db in
                    self?.heard(db, from: recorder)
                }
            } catch {
                guard phase == .listening, self.recorder === recorder else { return }
                self.error = error.localizedDescription
                endCloudListen(upload: false)
            }
        }
    }

    private func heard(_ db: Float, from recorder: CloudRecording) {
        guard phase == .listening, self.recorder === recorder else { return }
        level = level * 0.6 + SpeechGate.barLevel(db) * 0.4
        if case .stop(let heardSpeech) = gate.add(level: db, at: Date().timeIntervalSinceReferenceDate) {
            endCloudListen(upload: heardSpeech)
        }
    }

    /// Ends a cloud listen: uploads what was recorded, or deletes it and goes as an empty listen does.
    private func endCloudListen(upload: Bool) {
        let transport = transport
        let file = recordingFile
        recorder?.stop()
        recorder = nil
        recordingFile = nil
        self.transport = nil
        level = 0
        changedAt = Date()
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        guard upload, let file, let transport, FileManager.default.fileExists(atPath: file.path) else {
            if let file { try? FileManager.default.removeItem(at: file) }
            cloud = false
            phase = text.isEmpty && error == nil ? .idle : .review
            return
        }
        phase = .transcribing
        let names = vocabulary
        Task { settle(await recording.start(file: file, transport: transport, names: names)) }
    }

    /// Where an upload or a Retry came out. The review sheet shows the rest.
    private func settle(_ outcome: RecordingLifecycle.Outcome) {
        switch outcome {
        case .discarded:
            return
        case .text(let words):
            text = [text, words].filter { !$0.isEmpty }.joined(separator: " ")
            error = nil
        case .kept(let failure):
            error = failure.message
        case .lost(let failure):
            error = failure.message
            if failure.rejectsKey { keyRejected = true }
        case .expired:
            error = Self.expiredMessage
        }
        retrying = false
        cloud = false
        watchExpiry()
        phase = text.isEmpty && error == nil ? .idle : .review
    }

    private func watchExpiry() {
        expiry?.cancel()
        canRetry = recording.canRetry
        guard canRetry, let at = recording.expiresAt else { return }
        expiry = Task { [weak self] in
            try? await Task.sleep(for: .seconds(max(0, at.timeIntervalSinceNow)))
            guard !Task.isCancelled, let self, self.recording.expireIfDue() else { return }
            self.expired()
        }
    }

    private func expired() {
        expiry?.cancel()
        canRetry = false
        retrying = false
        error = Self.expiredMessage
    }

    private func stopRecorder() {
        recorder?.stop()
        recorder = nil
        transport = nil
        if let file = recordingFile { try? FileManager.default.removeItem(at: file) }
        recordingFile = nil
    }

    private func dropRecording() {
        expiry?.cancel()
        recording.discard()
        canRetry = false
        retrying = false
    }

    private static let expiredMessage = "That recording was over ten minutes old, so it was deleted. Say it again, or type instead."
}

@MainActor
protocol Listener: AnyObject {
    func start(heard: @escaping @MainActor (String) -> Void, level: @escaping @MainActor (Float) -> Void) async throws
    func stop()
}

enum VoiceError: LocalizedError {
    case denied
    case unavailable
    case micDenied
    case notRecording

    var errorDescription: String? {
        switch self {
        case .denied: return "Switchboard needs the microphone and speech recognition. Turn them on in Settings, or type instead."
        case .unavailable: return "This iPhone can't transcribe your language on the device, so nothing was recorded. Type instead."
        case .micDenied: return "Switchboard needs the microphone. Turn it on in Settings, or type instead."
        case .notRecording: return "Recording didn't start. Try again, or type instead."
        }
    }
}

/// Apple's newer speech model where the phone has it (iOS 26), else the older recognizer. Both
/// run on the device: audio never leaves the phone.
@MainActor
final class OnDeviceListener: Listener {
    private let vocabulary: [String]
    private var inner: Listener?
    private var stopped = false

    init(vocabulary: [String]) {
        self.vocabulary = vocabulary
    }

    func start(heard: @escaping @MainActor (String) -> Void, level: @escaping @MainActor (Float) -> Void) async throws {
        let inner: Listener
        if #available(iOS 26, *), let a = await AnalyzerListener.ready(vocabulary: vocabulary) {
            inner = a
        } else {
            inner = SpeechListener(vocabulary: vocabulary)
        }
        guard !stopped else { return }
        self.inner = inner
        try await inner.start(heard: heard, level: level)
    }

    func stop() {
        stopped = true
        inner?.stop()
    }
}

private func requestPermissions() async throws {
    let speech = await withCheckedContinuation { c in SFSpeechRecognizer.requestAuthorization { c.resume(returning: $0) } }
    guard speech == .authorized, await AVAudioApplication.requestRecordPermission() else { throw VoiceError.denied }
}

func activateAudioSession() throws {
    let session = AVAudioSession.sharedInstance()
    try session.setCategory(.record, mode: .measurement, options: .duckOthers)
    try session.setActive(true, options: .notifyOthersOnDeactivation)
}

/// Loudness from 0 to 1: about -50 dB is silence and -10 dB loud speech.
private func loudness(_ buffer: AVAudioPCMBuffer) -> Float? {
    guard let samples = buffer.floatChannelData?[0], buffer.frameLength > 0 else { return nil }
    var sum: Float = 0
    for i in 0..<Int(buffer.frameLength) { sum += samples[i] * samples[i] }
    let rms = (sum / Float(buffer.frameLength)).squareRoot()
    let db = 20 * log10(max(rms, 1e-6))
    return min(1, max(0, (db + 50) / 40))
}

/// SpeechAnalyzer with the long-form transcriber, iOS 26 and newer.
@available(iOS 26, *)
@MainActor
final class AnalyzerListener: Listener {
    private let transcriber: SpeechTranscriber
    private let vocabulary: [String]
    private let engine = AVAudioEngine()
    private var analyzer: SpeechAnalyzer?
    private var input: AsyncStream<AnalyzerInput>.Continuation?
    private var results: Task<Void, Never>?
    private static var downloading = false

    private init(transcriber: SpeechTranscriber, vocabulary: [String]) {
        self.transcriber = transcriber
        self.vocabulary = vocabulary
    }

    /// A listener if this phone has the model for its language installed. If it can have it but
    /// doesn't yet, the download starts and the older recognizer is used meanwhile.
    static func ready(vocabulary: [String]) async -> AnalyzerListener? {
        guard SpeechTranscriber.isAvailable,
              let locale = await SpeechTranscriber.supportedLocale(equivalentTo: .current) else { return nil }
        let transcriber = SpeechTranscriber(locale: locale, preset: .progressiveTranscription)
        switch await AssetInventory.status(forModules: [transcriber]) {
        case .installed:
            return AnalyzerListener(transcriber: transcriber, vocabulary: vocabulary)
        case .supported where !downloading:
            downloading = true
            Task {
                try? await AssetInventory.assetInstallationRequest(supporting: [transcriber])?.downloadAndInstall()
                downloading = false
            }
            return nil
        default:
            return nil
        }
    }

    func start(heard: @escaping @MainActor (String) -> Void, level: @escaping @MainActor (Float) -> Void) async throws {
        try await requestPermissions()
        guard let format = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else {
            throw VoiceError.unavailable
        }
        try activateAudioSession()

        let analyzer = SpeechAnalyzer(modules: [transcriber])
        self.analyzer = analyzer
        try await analyzer.prepareToAnalyze(in: format)
        let context = AnalysisContext()
        context.contextualStrings[.general] = vocabulary
        try await analyzer.setContext(context)
        let (stream, input) = AsyncStream<AnalyzerInput>.makeStream()
        self.input = input
        results = Task { [transcriber] in
            var done = ""
            do {
                for try await r in transcriber.results {
                    let words = String(r.text.characters)
                    if r.isFinal { done += words }
                    heard((done + (r.isFinal ? "" : words)).trimmingCharacters(in: .whitespaces))
                }
            } catch {}
        }
        try await analyzer.start(inputSequence: stream)

        let mic = engine.inputNode
        let micFormat = mic.outputFormat(forBus: 0)
        guard let converter = AVAudioConverter(from: micFormat, to: format) else { throw VoiceError.unavailable }
        mic.installTap(onBus: 0, bufferSize: 1024, format: micFormat, block: Self.tap(converter, format, input, level))
        engine.prepare()
        try engine.start()
    }

    /// Runs on the audio engine's thread, so it's built outside the main actor.
    private nonisolated static func tap(
        _ converter: AVAudioConverter, _ format: AVAudioFormat,
        _ input: AsyncStream<AnalyzerInput>.Continuation, _ level: @escaping @MainActor (Float) -> Void
    ) -> AVAudioNodeTapBlock {
        nonisolated(unsafe) let converter = converter
        nonisolated(unsafe) let format = format
        return { buffer, _ in
            if let l = loudness(buffer) { Task { @MainActor in level(l) } }
            let ratio = format.sampleRate / buffer.format.sampleRate
            guard let out = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 1) else { return }
            nonisolated(unsafe) var fed = false
            var error: NSError?
            converter.convert(to: out, error: &error) { _, status in
                if fed { status.pointee = .noDataNow; return nil }
                fed = true
                status.pointee = .haveData
                return buffer
            }
            if error == nil, out.frameLength > 0 { input.yield(AnalyzerInput(buffer: out)) }
        }
    }

    func stop() {
        engine.stop()
        engine.inputNode.removeTap(onBus: 0)
        input?.finish()
        results?.cancel()
        let analyzer = analyzer
        Task { await analyzer?.cancelAndFinishNow() }
        input = nil
        results = nil
        self.analyzer = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }
}

/// The older recognizer, held to the device.
@MainActor
final class SpeechListener: Listener {
    private let vocabulary: [String]
    private let engine = AVAudioEngine()
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var task: SFSpeechRecognitionTask?

    init(vocabulary: [String]) {
        self.vocabulary = vocabulary
    }

    func start(heard: @escaping @MainActor (String) -> Void, level: @escaping @MainActor (Float) -> Void) async throws {
        try await requestPermissions()
        guard let recognizer = SFSpeechRecognizer(), recognizer.isAvailable, recognizer.supportsOnDeviceRecognition else {
            throw VoiceError.unavailable
        }
        try activateAudioSession()

        let request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        request.addsPunctuation = true
        request.contextualStrings = vocabulary
        self.request = request
        task = recognizer.recognitionTask(with: request, resultHandler: Self.resultHandler(heard))
        let input = engine.inputNode
        input.installTap(onBus: 0, bufferSize: 1024, format: input.outputFormat(forBus: 0), block: Self.tap(request, level))
        engine.prepare()
        try engine.start()
    }

    // These run on the recognizer's and the audio engine's own threads, so they're built outside
    // the main actor.

    private nonisolated static func resultHandler(
        _ heard: @escaping @MainActor (String) -> Void
    ) -> @Sendable (SFSpeechRecognitionResult?, (any Error)?) -> Void {
        { result, _ in
            guard let words = result?.bestTranscription.formattedString else { return }
            Task { @MainActor in heard(words) }
        }
    }

    private nonisolated static func tap(
        _ request: SFSpeechAudioBufferRecognitionRequest, _ level: @escaping @MainActor (Float) -> Void
    ) -> AVAudioNodeTapBlock {
        nonisolated(unsafe) let request = request
        return { buffer, _ in
            request.append(buffer)
            if let l = loudness(buffer) { Task { @MainActor in level(l) } }
        }
    }

    func stop() {
        engine.stop()
        engine.inputNode.removeTap(onBus: 0)
        request?.endAudio()
        task?.cancel()
        request = nil
        task = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }
}

/// Plays a phrase word by word, for UI tests and the simulator: `SB_FAKE_VOICE`.
@MainActor
final class ScriptedListener: Listener {
    private let words: [String]
    private var task: Task<Void, Never>?

    init(text: String) {
        words = text.split(separator: " ").map(String.init)
    }

    func start(heard: @escaping @MainActor (String) -> Void, level: @escaping @MainActor (Float) -> Void) async throws {
        let words = words
        task = Task {
            var tick = 0
            var said = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(60))
                tick += 1
                let speaking = said < words.count
                level(speaking ? Float.random(in: 0.45...1) : Float.random(in: 0.05...0.15))
                if tick > 6, tick % 4 == 0, said < words.count {
                    said += 1
                    heard(words.prefix(said).joined(separator: " "))
                }
            }
        }
    }

    func stop() {
        task?.cancel()
    }
}

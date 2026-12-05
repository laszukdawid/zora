import AVFAudio
import Accelerate
import CoreAudio
import CoreML
import Foundation
import os

private let log = Logger(subsystem: "dev.zora.agent", category: "voice")

/// Owner voice verification (experimental): a WeSpeaker speaker-embedding model scores how much a stretch of
/// speech sounds like the enrolled owner. Audio and voiceprints stay on this Mac; the core only sees scores.
public enum VoiceID {
    public static let sampleRate = 16_000.0
    /// Pinned revision of FluidInference/speaker-diarization-coreml (pyannote WeSpeaker, CC-BY-4.0).
    static let modelRevision = "7eab74f3463c736418d0eb10296261ae581146c9"
    static let modelName = "wespeaker_v2.mlmodelc"
    static let modelFiles = ["coremldata.bin", "metadata.json", "model.mil", "weights/weight.bin", "analytics/coremldata.bin"]

    /// `ZORA_VOICE_DIR` overrides it (testing with another voiceprint).
    public static var directory: URL {
        if let d = ProcessInfo.processInfo.environment["ZORA_VOICE_DIR"] { return URL(fileURLWithPath: d) }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support/Zora/voice")
    }
    static var modelURL: URL { directory.appendingPathComponent(modelName) }
    public static var profileURL: URL { directory.appendingPathComponent("owner.json") }

    public static var modelInstalled: Bool {
        FileManager.default.fileExists(atPath: modelURL.appendingPathComponent("weights/weight.bin").path)
    }

    /// Downloads the ~8 MB model once.
    public static func installModel() async throws {
        if modelInstalled { return }
        let fm = FileManager.default
        try fm.createDirectory(at: directory, withIntermediateDirectories: true)
        let tmp = directory.appendingPathComponent("download-\(UUID().uuidString)")
        defer { try? fm.removeItem(at: tmp) }
        for file in modelFiles {
            let url = URL(string: "https://huggingface.co/FluidInference/speaker-diarization-coreml/resolve/\(modelRevision)/\(modelName)/\(file)")!
            let (data, response) = try await URLSession.shared.data(from: url)
            guard (response as? HTTPURLResponse)?.statusCode == 200 else { throw VoiceError("cannot download \(file) (\(response))") }
            let dest = tmp.appendingPathComponent(file)
            try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
            try data.write(to: dest)
        }
        try? fm.removeItem(at: modelURL)
        try fm.moveItem(at: tmp, to: modelURL)
    }
}

public struct VoiceError: Error, CustomStringConvertible {
    public let description: String
    public init(_ d: String) { description = d }
}

/// Cosine similarity to the owner's voiceprint, lowest and highest over a segment's windows.
public struct VoiceScore: Sendable, Equatable {
    public var min: Float
    public var max: Float
}

/// The enrolled owner: one L2-normalised 256-value embedding.
public struct VoiceProfile: Codable, Sendable {
    public var model: String
    public var embedding: [Float]
    public var seconds: Double
    public var created: Date

    public init(model: String, embedding: [Float], seconds: Double, created: Date) {
        self.model = model; self.embedding = embedding; self.seconds = seconds; self.created = created
    }

    public static func load() -> VoiceProfile? {
        guard let data = try? Data(contentsOf: VoiceID.profileURL) else { return nil }
        return try? JSONDecoder().decode(VoiceProfile.self, from: data)
    }

    public func save() throws {
        try FileManager.default.createDirectory(at: VoiceID.directory, withIntermediateDirectories: true)
        try JSONEncoder().encode(self).write(to: VoiceID.profileURL, options: [.atomic])
        chmod(VoiceID.profileURL.path, 0o600)
    }
}

/// Runs the WeSpeaker model: up to 10 s of 16 kHz mono audio in, a normalised 256-value embedding out.
public final class VoiceEmbedder: @unchecked Sendable {
    private let model: MLModel
    private let lock = NSLock()
    private static let window = 160_000
    private static let maskFrames = 589

    public init() throws {
        guard VoiceID.modelInstalled else { throw VoiceError("voice model not installed; run `zora voice enroll`") }
        model = try MLModel(contentsOf: VoiceID.modelURL)
    }

    /// Short audio is repeated to fill the model's 10 s input, as FluidAudio does.
    public func embed(_ audio: ArraySlice<Float>) throws -> [Float] {
        let audio = audio.prefix(Self.window)
        guard !audio.isEmpty else { throw VoiceError("no audio") }
        return try lock.withLock {
            let wave = try MLMultiArray(shape: [3, NSNumber(value: Self.window)], dataType: .float32)
            let mask = try MLMultiArray(shape: [3, NSNumber(value: Self.maskFrames)], dataType: .float32)
            let w = wave.dataPointer.assumingMemoryBound(to: Float.self)
            let m = mask.dataPointer.assumingMemoryBound(to: Float.self)
            w.initialize(repeating: 0, count: wave.count)
            m.initialize(repeating: 0, count: mask.count)
            Self.repeatFill(Array(audio), into: w, count: Self.window)
            let active = min((Self.maskFrames * audio.count + Self.window / 2) / Self.window, Self.maskFrames)
            Self.repeatFill([Float](repeating: 1, count: max(active, 1)), into: m, count: Self.maskFrames)
            let input = try MLDictionaryFeatureProvider(dictionary: ["waveform": wave, "mask": mask])
            let out = try model.prediction(from: input)
            guard let e = out.featureValue(for: "embedding")?.multiArrayValue else { throw VoiceError("model gave no embedding") }
            let p = e.dataPointer.assumingMemoryBound(to: Float.self)
            return try Self.normalized(Array(UnsafeBufferPointer(start: p, count: 256)))
        }
    }

    private static func repeatFill(_ src: [Float], into dst: UnsafeMutablePointer<Float>, count: Int) {
        var i = 0
        while i < count {
            let n = min(src.count, count - i)
            src.withUnsafeBufferPointer { dst.advanced(by: i).update(from: $0.baseAddress!, count: n) }
            i += n
        }
    }

    static func normalized(_ v: [Float]) throws -> [Float] {
        let norm = sqrt(vDSP.sumOfSquares(v))
        guard norm.isFinite, norm > 1e-6 else { throw VoiceError("empty embedding") }
        return vDSP.divide(v, norm)
    }
}

/// Scores speech against the enrolled owner.
public final class VoiceScorer: @unchecked Sendable {
    public let embedder: VoiceEmbedder
    public let profile: VoiceProfile
    /// Less than this much audio isn't scored.
    public static let minSeconds = 0.5
    /// Longer segments are split into windows of about this length, so one voice can't hide another.
    public static let windowSeconds = 3.0

    public init(embedder: VoiceEmbedder, profile: VoiceProfile) {
        self.embedder = embedder
        self.profile = profile
    }

    /// The enrolled owner and the model, or nil when there's no voiceprint yet.
    public static func loadIfEnrolled() -> VoiceScorer? {
        guard let profile = VoiceProfile.load() else { return nil }
        do {
            return VoiceScorer(embedder: try VoiceEmbedder(), profile: profile)
        } catch {
            log.error("voice model unavailable: \(String(describing: error), privacy: .public)")
            return nil
        }
    }

    public func similarity(_ audio: ArraySlice<Float>) throws -> Float {
        vDSP.dot(try embedder.embed(audio), profile.embedding)
    }

    /// Scores only the voiced part: a transcript line's time range also covers the pause before it.
    public func score(_ audio: [Float]) -> VoiceScore? {
        let audio = Self.voiced(audio)
        let rate = Int(VoiceID.sampleRate)
        guard Double(audio.count) >= Self.minSeconds * VoiceID.sampleRate else { return nil }
        var scores: [Float] = []
        for w in Self.windows(count: audio.count, rate: rate) {
            if let s = try? similarity(audio[w]) { scores.append(s) }
        }
        guard let lo = scores.min(), let hi = scores.max() else { return nil }
        return VoiceScore(min: lo, max: hi)
    }

    /// Keeps the 100 ms frames within 20 dB of the loudest ones (and above near-silence).
    public static func voiced(_ audio: [Float]) -> [Float] {
        let frame = Int(VoiceID.sampleRate) / 10
        guard audio.count >= frame else { return [] }
        let frames = stride(from: 0, through: audio.count - frame, by: frame).map { audio[$0..<$0 + frame] }
        let rms = frames.map { sqrt(vDSP.meanSquare($0)) }
        let loud = rms.sorted()[min(rms.count - 1, rms.count * 95 / 100)]
        let gate = max(loud * 0.1, 0.002)
        return zip(frames, rms).filter { $0.1 > gate }.flatMap { $0.0 }
    }

    /// ~3 s windows; a short remainder joins the last one.
    static func windows(count: Int, rate: Int) -> [Range<Int>] {
        let size = Int(windowSeconds) * rate
        guard count > size + size / 2 else { return [0..<count] }
        var out: [Range<Int>] = []
        var a = 0
        while count - a > size + size / 2 {
            out.append(a..<(a + size))
            a += size
        }
        out.append(a..<count)
        return out
    }
}

/// The last minute of microphone audio at 16 kHz mono, in memory only, so a final segment can be scored.
final class VoiceRing: @unchecked Sendable {
    private let lock = NSLock()
    private var samples: [Float] = []
    /// Host time of `samples[0]`.
    private var start: HostSeconds = 0
    private let capacity = Int(VoiceID.sampleRate) * 60

    func append(_ s: [Float], at host: HostSeconds) {
        lock.withLock {
            let expected = start + Double(samples.count) / VoiceID.sampleRate
            if samples.isEmpty || abs(host - expected) > 0.25 {
                samples = s
                start = host
                return
            }
            samples += s
            if samples.count > capacity + capacity / 6 {
                let drop = samples.count - capacity
                samples.removeFirst(drop)
                start += Double(drop) / VoiceID.sampleRate
            }
        }
    }

    func slice(from a: HostSeconds, to b: HostSeconds) -> [Float] {
        lock.withLock {
            let i = max(0, Int(((a - start) * VoiceID.sampleRate).rounded()))
            let j = min(samples.count, Int(((b - start) * VoiceID.sampleRate).rounded()))
            return i < j ? Array(samples[i..<j]) : []
        }
    }

    func reset() {
        lock.withLock { samples = []; start = 0 }
    }
}

/// Converts any PCM buffer to 16 kHz mono Float32.
public final class MonoResampler {
    public init() {}
    private var converter: AVAudioConverter?
    private let target = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: VoiceID.sampleRate, channels: 1, interleaved: false)!

    public func convert(_ buffer: AVAudioPCMBuffer) -> [Float]? {
        if converter == nil || converter?.inputFormat != buffer.format {
            converter = AVAudioConverter(from: buffer.format, to: target)
        }
        guard let converter else { return nil }
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * target.sampleRate / buffer.format.sampleRate) + 32
        guard let out = AVAudioPCMBuffer(pcmFormat: target, frameCapacity: capacity) else { return nil }
        var supplied = false
        var error: NSError?
        let status = converter.convert(to: out, error: &error) { _, inputStatus in
            if supplied { inputStatus.pointee = .noDataNow; return nil }
            supplied = true
            inputStatus.pointee = .haveData
            return buffer
        }
        guard status != .error, let ch = out.floatChannelData else { return nil }
        return Array(UnsafeBufferPointer(start: ch[0], count: Int(out.frameLength)))
    }
}

/// Whether this Mac's own speakers are playing (built-in speakers or a display's), sampled twice a second.
/// Headphones, AirPods and other outputs don't count.
public final class PlaybackMonitor: @unchecked Sendable {
    private let lock = NSLock()
    private var lastPlaying: HostSeconds = -.infinity
    private var timer: DispatchSourceTimer?

    public init() {}

    public func start() {
        let t = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
        t.schedule(deadline: .now(), repeating: .milliseconds(500), leeway: .milliseconds(100))
        t.setEventHandler { [weak self] in
            if Self.speakersPlaying() { self?.lock.withLock { self?.lastPlaying = HostClock.now() } }
        }
        t.resume()
        timer = t
    }

    public func stop() { timer?.cancel(); timer = nil }

    /// Playing at any point from a second before `start` until now.
    public func wasPlaying(since start: HostSeconds) -> Bool {
        lock.withLock { lastPlaying >= start - 1 }
    }

    public static func speakersPlaying() -> Bool {
        guard let device = defaultOutput() else { return false }
        guard get(device, kAudioDevicePropertyDeviceIsRunningSomewhere, as: UInt32.self) == 1 else { return false }
        switch get(device, kAudioDevicePropertyTransportType, as: UInt32.self) {
        case kAudioDeviceTransportTypeBuiltIn:
            // 'ispk' internal speakers; 'hdpn' headphones on the jack.
            return get(device, kAudioDevicePropertyDataSource, scope: kAudioDevicePropertyScopeOutput, as: UInt32.self) != 0x6864_706E
        case kAudioDeviceTransportTypeHDMI, kAudioDeviceTransportTypeDisplayPort:
            return true
        default:
            return false
        }
    }

    /// A one-line description for `zora voice status`.
    public static func describe() -> String {
        guard let device = defaultOutput() else { return "no output device" }
        let running = get(device, kAudioDevicePropertyDeviceIsRunningSomewhere, as: UInt32.self) == 1
        return "\(speakersPlaying() ? "speakers playing" : running ? "output running, not speakers" : "quiet")"
    }

    private static func defaultOutput() -> AudioObjectID? {
        let id = get(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice, as: AudioObjectID.self)
        return id.flatMap { $0 == kAudioObjectUnknown ? nil : $0 }
    }

    private static func get<T>(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector,
                               scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal, as: T.Type) -> T? {
        var address = AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectHasProperty(object, &address) else { return nil }
        var size = UInt32(MemoryLayout<T>.size)
        let p = UnsafeMutableRawPointer.allocate(byteCount: Int(size), alignment: MemoryLayout<T>.alignment)
        defer { p.deallocate() }
        guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, p) == noErr else { return nil }
        return p.load(as: T.self)
    }
}

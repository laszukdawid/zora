import AVFAudio
import Accelerate
import Foundation
import ZoraMac
import os

let voiceUsage = """
usage: zora voice <command>

  enroll [--seconds 60] [--file <audio>]
                      Record your voice (or use a recording of only you) and save it as the owner's voiceprint.
  record <out.wav> [--seconds 60]
                      Record the microphone to a file for testing (16 kHz mono); Enter stops early.
  score <audio>       Transcribe a recording and show how much each line sounds like you.
  status              Show the voiceprint, the voice settings and whether the speakers are playing.
  forget              Delete the voiceprint.

Enrolling sets the threshold and offers to turn it on; change both later in Settings → Voice.
"""

private let enrollText = """
For about a minute, speak at your normal distance and volume. Zora is paused meanwhile.

  1. Read this:
     The quick brown fox jumps over the lazy dog, and then it naps in the sun.
     I'd like the parser to handle empty input, so please add a test for that case.
     Numbers help too: one, two, three, four, five, six, seven, eight, nine, ten.

  2. Say these the way you'd give a command, with a short pause between them:
     Hey Zora.  Run the tests.  Do it, Zora.  Stop.  Cancel that.  Yes.  No, not that one.

  3. Then talk freely, as you would to a colleague, until the countdown ends.
"""

func voiceCommand(_ rest: [String]) async throws -> Int32 {
    func option(_ name: String) -> String? {
        rest.firstIndex(of: name).flatMap { $0 + 1 < rest.count ? rest[$0 + 1] : nil }
    }
    switch rest.first {
    case "enroll":
        try await VoiceID.installModel()
        let audio: [Float]
        if let file = option("--file") {
            audio = try readMono(URL(fileURLWithPath: expandTilde(file)))
        } else {
            guard await Microphone.request() else { throw CLIError("microphone access denied") }
            let seconds = Double(option("--seconds") ?? "60") ?? 60
            // The text has the wake phrases in it, so a running Zora would otherwise act on them.
            let wasListening = (await core.run(["status"])).out.contains("listening: on")
            if wasListening, (await core.run(["pause", "5m"])).ok {
                print("Zora is paused while you enroll (it resumes afterwards, or by itself in 5 min).\n")
            }
            print(enrollText)
            do {
                audio = try await recordMic(seconds: seconds, countdown: true)
            } catch {
                if wasListening { _ = await core.run(["resume"]) }
                throw error
            }
            if wasListening { _ = await core.run(["resume"]) }
        }
        let speech = VoiceScorer.voiced(audio)
        let secs = Double(speech.count) / VoiceID.sampleRate
        print(String(format: "speech: %.0f s of %.0f s", secs, Double(audio.count) / VoiceID.sampleRate))
        guard secs >= 15 else { throw CLIError("need at least 15 s of speech; try again a bit closer or louder") }
        let embedder = try VoiceEmbedder()
        let rate = Int(VoiceID.sampleRate), size = 3 * rate
        let starts = Array(stride(from: 0, to: speech.count - rate, by: size))
        let embeddings = try starts.map { try embedder.embed(speech[$0..<min($0 + size, speech.count)]) }
        var sum = [Float](repeating: 0, count: 256)
        for e in embeddings { sum = vDSP.add(sum, e) }
        let profile = VoiceProfile(model: "wespeaker_v2", embedding: try normalize(sum), seconds: secs, created: Date())
        // Calibration: score 0.75 s pieces (about the voiced part of a short command) against a voiceprint built
        // without the 3 s window they came from, so the threshold reflects how well short, unseen lines of yours match.
        let piece = rate * 3 / 4
        var short: [Float] = []
        for (k, a) in starts.enumerated() {
            let others = try normalize(vDSP.subtract(sum, embeddings[k]))
            for b in stride(from: a, to: min(a + size, speech.count) - piece + 1, by: piece) {
                short.append(vDSP.dot(try embedder.embed(speech[b..<b + piece]), others))
            }
        }
        short.sort()
        let p10 = short[short.count / 10]
        let threshold = min(max(p10 - 0.05, 0.2), 0.5)
        print(String(format: "your short phrases score %.2f–%.2f (median %.2f); threshold set to %.2f",
                     short.first ?? 0, short.last ?? 0, short[short.count / 2], threshold))
        try profile.save()
        print("saved:", VoiceID.profileURL.path)
        var voice: [String: Any] = ["threshold": threshold]
        let current = try? await core.settings().voice
        if current?.commands != "owner", isatty(STDIN_FILENO) != 0 {
            print("\nOnly run commands spoken in your voice? [Y/n] ", terminator: "")
            if !(readLine() ?? "").lowercased().hasPrefix("n") { voice["commands"] = "owner" }
        }
        let json = String(data: try JSONSerialization.data(withJSONObject: ["voice": voice]), encoding: .utf8)!
        let r = await core.run(["settings", "set", json])
        guard r.ok else { throw CLIError("voiceprint saved, but the settings weren't: \(r.message)") }
        let mode = (voice["commands"] as? String ?? current?.commands) == "owner"
            ? "Only your voice runs commands now." : "Anyone can still run commands (Settings → Voice to change it)."
        print("\(mode) Zora picks up the voiceprint within a few seconds.")
        print("If it misses you, lower the threshold in Settings → Voice; if it reacts to others, raise it.")
        return 0

    case "record":
        guard rest.count >= 2 else { throw CLIError(voiceUsage) }
        guard await Microphone.request() else { throw CLIError("microphone access denied") }
        let url = URL(fileURLWithPath: expandTilde(rest[1]))
        let seconds = Double(option("--seconds") ?? "60") ?? 60
        print("recording to \(url.path) for up to \(Int(seconds)) s; press Enter to stop")
        let audio = try await recordMic(seconds: seconds, countdown: false)
        try writeWav(audio, to: url)
        print(String(format: "wrote %.1f s", Double(audio.count) / VoiceID.sampleRate))
        return 0

    case "score":
        guard rest.count >= 2 else { throw CLIError(voiceUsage) }
        let url = URL(fileURLWithPath: expandTilde(rest[1]))
        guard FileManager.default.fileExists(atPath: url.path) else { throw CLIError("no such file: \(url.path)") }
        guard let scorer = VoiceScorer.loadIfEnrolled() else { throw CLIError("no voiceprint yet; run `zora voice enroll`") }
        let threshold = (try? await core.settings().voice?.threshold) ?? 0.5
        let locale = Locale(identifier: (try? await core.settings().locale) ?? "en-US")
        let lines = OSAllocatedUnfairLock(initialState: [TranscriptSegment]())
        let pipeline = SpeechPipeline(locale: locale, useDetector: true) { event in
            if case .segment(let s) = event { lines.withLock { $0.append(s) } }
        }
        pipeline.voice = scorer
        try await pipeline.prepare()
        try await pipeline.transcribeFile(url, realTime: false)
        let segs = lines.withLock { $0 }
        let t0 = segs.first?.start ?? 0
        print(String(format: "threshold %.2f (voice.threshold in the config)\n", threshold))
        for s in segs {
            let who: String, nums: String
            if let v = s.voice {
                who = v.min >= threshold ? "me" : v.max < threshold ? "them" : "mixed"
                nums = v.min == v.max ? String(format: "%.2f", v.min) : String(format: "%.2f–%.2f", v.min, v.max)
            } else {
                who = "?"
                nums = "short"
            }
            print(String(format: "%6.1fs  %-5@ %-9@ %@", s.start - t0, who as NSString, nums as NSString, s.text as NSString))
        }
        return 0

    case "status":
        print("model:", VoiceID.modelInstalled ? "installed" : "not installed")
        if let p = VoiceProfile.load() {
            print("voiceprint: enrolled \(p.created.formatted()) from \(Int(p.seconds)) s of speech")
        } else {
            print("voiceprint: none (zora voice enroll)")
        }
        if let v = try? await core.settings().voice {
            print("commands from: \(v.commands), threshold \(v.threshold), ignore while speakers play: \(v.blockWhilePlaying)")
        }
        print("speakers:", PlaybackMonitor.describe())
        return 0

    case "forget":
        try? FileManager.default.removeItem(at: VoiceID.profileURL)
        print("voiceprint deleted. In owner mode no command runs until you enroll again (Settings → Voice turns it off).")
        return 0

    default:
        print(voiceUsage)
        return rest.first == nil || rest.first == "help" ? 0 : 2
    }
}

private func normalize(_ v: [Float]) throws -> [Float] {
    let n = sqrt(vDSP.sumOfSquares(v))
    guard n > 1e-6 else { throw CLIError("empty voiceprint") }
    return vDSP.divide(v, n)
}

private func readMono(_ url: URL) throws -> [Float] {
    guard FileManager.default.fileExists(atPath: url.path) else { throw CLIError("no such file: \(url.path)") }
    let file = try AVAudioFile(forReading: url)
    guard let buf = AVAudioPCMBuffer(pcmFormat: file.processingFormat, frameCapacity: AVAudioFrameCount(file.length)) else {
        throw CLIError("cannot read \(url.path)")
    }
    try file.read(into: buf)
    guard let mono = MonoResampler().convert(buf) else { throw CLIError("cannot convert \(url.path)") }
    return mono
}

private func writeWav(_ audio: [Float], to url: URL) throws {
    let settings: [String: Any] = [AVFormatIDKey: kAudioFormatLinearPCM, AVSampleRateKey: VoiceID.sampleRate,
                                   AVNumberOfChannelsKey: 1, AVLinearPCMBitDepthKey: 16, AVLinearPCMIsFloatKey: false]
    let file = try AVAudioFile(forWriting: url, settings: settings, commonFormat: .pcmFormatFloat32, interleaved: false)
    let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: VoiceID.sampleRate, channels: 1, interleaved: false)!
    guard let buf = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(audio.count)) else { return }
    buf.frameLength = AVAudioFrameCount(audio.count)
    audio.withUnsafeBufferPointer { buf.floatChannelData![0].update(from: $0.baseAddress!, count: audio.count) }
    try file.write(from: buf)
}

/// Records the default microphone as 16 kHz mono until `seconds` pass (or Enter, when not counting down).
private func recordMic(seconds: Double, countdown: Bool) async throws -> [Float] {
    let engine = AVAudioEngine()
    let input = engine.inputNode
    let format = input.outputFormat(forBus: 0)
    guard format.sampleRate > 0 else { throw CLIError("no microphone") }
    let resampler = MonoResampler()
    let audio = OSAllocatedUnfairLock(initialState: [Float]())
    input.installTap(onBus: 0, bufferSize: AVAudioFrameCount(format.sampleRate / 10), format: format) { buffer, _ in
        if let mono = resampler.convert(buffer) { audio.withLock { $0 += mono } }
    }
    engine.prepare()
    try engine.start()
    let stopped = OSAllocatedUnfairLock(initialState: false)
    if !countdown, isatty(STDIN_FILENO) != 0 {
        Thread.detachNewThread { _ = readLine(); stopped.withLock { $0 = true } }
    }
    let start = Date()
    var shown = -1
    while Date().timeIntervalSince(start) < seconds, !stopped.withLock({ $0 }) {
        let left = Int(seconds - Date().timeIntervalSince(start))
        if countdown, left != shown {
            shown = left
            FileHandle.standardError.write(Data(String(format: "\r  %2d s left ", left).utf8))
        }
        try await Task.sleep(for: .milliseconds(100))
    }
    if countdown { FileHandle.standardError.write(Data("\r  done.       \n".utf8)) }
    input.removeTap(onBus: 0)
    engine.stop()
    return audio.withLock { $0 }
}

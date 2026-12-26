import Foundation
import os

/// Runs the bundled `zorad` for the settings the menu bar changes, so pause state and config validation live in
/// one place for every platform's tray.
struct ZoradCLI: Sendable {
    let path: String
    let configPath: String?
    var timeout: TimeInterval = 10

    struct Result: Sendable {
        let code: Int32
        let out: String
        let err: String
        /// No answer in time: the change may or may not have been saved.
        var timedOut = false
        var ok: Bool { code == 0 }
        /// The error lines, or a fallback when `zorad` printed none.
        var message: String {
            let e = err.trimmingCharacters(in: .whitespacesAndNewlines)
            return e.isEmpty ? "zorad exited with status \(code)" : e
        }
    }

    func run(_ args: [String]) async -> Result {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: path)
        process.arguments = (configPath.map { ["--config", $0] } ?? []) + args
        let out = Pipe(), err = Pipe()
        process.standardOutput = out
        process.standardError = err
        process.standardInput = FileHandle.nullDevice
        let timeout = self.timeout
        let path = self.path
        return await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                do { try process.run() } catch {
                    cont.resume(returning: Result(code: -1, out: "", err: "cannot run \(path): \(error.localizedDescription)"))
                    return
                }
                // A hung child must not leave the menu or the settings window disabled for good.
                let timedOut = OSAllocatedUnfairLock(initialState: false)
                let pid = process.processIdentifier
                let timer = DispatchWorkItem {
                    guard process.isRunning else { return }
                    timedOut.withLock { $0 = true }
                    process.terminate()
                    DispatchQueue.global().asyncAfter(deadline: .now() + 2) {
                        if process.isRunning { kill(pid, SIGKILL) }
                    }
                }
                DispatchQueue.global().asyncAfter(deadline: .now() + timeout, execute: timer)
                // Drain both pipes while it runs, so neither can fill up and block the child.
                let o = PipeDrain(out), e = PipeDrain(err)
                process.waitUntilExit()
                // The child's own output is already in the pipes. EOF never comes if another process inherited them.
                let outData = o.finish(), errData = e.finish()
                timer.cancel()
                let late = timedOut.withLock { $0 }
                cont.resume(returning: Result(
                    code: process.terminationStatus,
                    out: String(decoding: outData, as: UTF8.self),
                    err: late
                        ? "zorad did not answer within \(Int(timeout)) s; the change may or may not have been saved"
                        : String(decoding: errData, as: UTF8.self),
                    timedOut: late))
            }
        }
    }
}

/// What `zorad settings` prints: the settings the menu bar edits, plus what the app needs to know about the config.
struct CoreSettings: Decodable, Sendable {
    struct Phrases: Decodable, Sendable { var start: [String]; var end: [String]; var cancel: [String] }
    var wakeNames: [String]
    var phrases: Phrases
    /// The default harness id: `claude`, `codex`, `pi`, `custom`, or one defined by hand in the config.
    var harness: String
    /// The `custom` harness's command line; empty when there is none.
    var customCommand: String
    /// Each configured harness's project folder (empty when it has none yet).
    var harnessWorkspaces: [String: String]
    var workspace: String
    var locale: String
    var dictationBundleIDs: [String]
    struct Voice: Decodable, Sendable { var commands: String; var threshold: Float; var blockWhilePlaying: Bool }
    /// Missing from an older core.
    var voice: Voice?
    var problems: [String]

    static func decode(_ out: String) -> CoreSettings? {
        try? JSONDecoder().decode(CoreSettings.self, from: Data(out.utf8))
    }
}

extension ZoradCLI {
    /// Reads the settings (creating a default config file if there is none). `dryRun` reports problems as
    /// `zorad run --dry-run` sees them.
    func settings(dryRun: Bool = false) async throws -> CoreSettings {
        let r = await run(["settings"] + (dryRun ? ["--dry-run"] : []))
        guard r.ok else { throw SettingsError(message: r.message) }
        guard let s = CoreSettings.decode(r.out) else { throw SettingsError(message: "unexpected output from zorad settings") }
        return s
    }
}

struct SettingsError: Error, CustomStringConvertible {
    let message: String
    var description: String { message }
}

/// Collects what a pipe delivers until EOF or `finish()`, then closes the read end. State is confined to `queue`.
private final class PipeDrain: @unchecked Sendable {
    /// `FIONREAD`, `_IOR('f', 127, int)`: a macro Swift does not import.
    private static let fionread: UInt = 0x4004_667F
    private let fd: Int32
    private let queue = DispatchQueue(label: "zorad-pipe", qos: .userInitiated)
    private let source: DispatchSourceRead
    private var data = Data()

    init(_ pipe: Pipe) {
        let handle = pipe.fileHandleForReading
        fd = handle.fileDescriptor
        source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
        source.setEventHandler { [weak self] in
            guard let self else { return }
            // Readable with nothing to read means EOF.
            if !readAvailable() { source.cancel() }
        }
        source.setCancelHandler { try? handle.close() }
        source.activate()
    }

    /// What has arrived so far, without waiting for EOF.
    func finish() -> Data {
        queue.sync {
            if !source.isCancelled {
                _ = readAvailable()
                source.cancel()
            }
            return data
        }
    }

    /// Reads only the bytes already in the pipe, so it neither blocks nor follows a process that keeps writing.
    private func readAvailable() -> Bool {
        var count: Int32 = 0
        guard ioctl(fd, Self.fionread, &count) == 0, count > 0 else { return false }
        var chunk = [UInt8](repeating: 0, count: Int(count))
        var got = 0
        while got < chunk.count {
            let n = chunk.withUnsafeMutableBytes { read(fd, $0.baseAddress! + got, $0.count - got) }
            if n < 0 && errno == EINTR { continue }
            guard n > 0 else { break }
            got += n
        }
        data.append(contentsOf: chunk[..<got])
        return got > 0
    }
}

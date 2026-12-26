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
                let deadline = DispatchTime.now() + 1
                let outData = o.finish(by: deadline), errData = e.finish(by: deadline)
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

/// Collects what a pipe delivers until EOF, or until the caller stops waiting for it.
private final class PipeDrain: Sendable {
    private let handle: FileHandle
    private let data = OSAllocatedUnfairLock(initialState: Data())
    private let eof = DispatchSemaphore(value: 0)

    init(_ pipe: Pipe) {
        handle = pipe.fileHandleForReading
        handle.readabilityHandler = { [data, eof] h in
            let chunk = h.availableData
            if chunk.isEmpty {
                h.readabilityHandler = nil
                eof.signal()
            } else {
                data.withLock { $0.append(chunk) }
            }
        }
    }

    func finish(by deadline: DispatchTime) -> Data {
        _ = eof.wait(timeout: deadline)
        handle.readabilityHandler = nil
        return data.withLock { $0 }
    }
}

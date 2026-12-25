import CoreGraphics
import Foundation

// `zora-platform` for macOS: what the core asks of the desktop (docs/protocol.md). It runs under Zora.app, whose
// Screen Recording permission it uses.

let needs = "Zora.app needs Screen Recording (System Settings → Privacy & Security), and macOS applies it only "
    + "after Zora is quit and reopened."

func fail(_ why: String) -> Never {
    FileHandle.standardError.write(Data((why + "\n").utf8))
    exit(1)
}

func printJSON(_ value: Any) {
    guard let data = try? JSONSerialization.data(withJSONObject: value) else { fail("cannot write JSON") }
    FileHandle.standardOutput.write(data)
}

/// Becomes `argv`, so stopping this program stops it.
func become(_ argv: [String]) -> Never {
    var c = argv.map { strdup($0) }
    c.append(nil)
    execv(argv[0], c)
    fail("cannot run \(argv[0]): \(String(cString: strerror(errno)))")
}

/// The ordinary windows on screen, front to back. Titles are empty without Screen Recording.
func windows() -> [[String: String]] {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
    var out: [[String: String]] = []
    for w in list as? [[String: Any]] ?? [] {
        guard w[kCGWindowLayer as String] as? Int == 0,
              let app = w[kCGWindowOwnerName as String] as? String, !app.isEmpty else { continue }
        let title = w[kCGWindowName as String] as? String ?? ""
        // Untitled helper windows add nothing once the app is listed.
        if title.isEmpty && out.contains(where: { $0["app"] == app }) { continue }
        let window = ["app": app, "title": title]
        if !out.contains(window) { out.append(window) }
    }
    return out
}

var stopRequested: sig_atomic_t = 0

/// Records the main screen until SIGINT or for `seconds`. `screencapture -v` can't be used: every signal that stops it
/// throws the file away.
func record(_ path: String, _ seconds: Int) {
    let args = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
                "-f", "avfoundation", "-pixel_format", "nv12", "-capture_cursor", "1", "-framerate", "30",
                "-i", "Capture screen 0:none", "-t", String(seconds),
                // Half the Retina size keeps the hardware encoder happy and the file small.
                "-vf", "scale=trunc(iw/4)*2:-2", "-c:v", "h264_videotoolbox", "-allow_sw", "1",
                "-b:v", "6M", "-y", path]
    // Its messages go to an unnamed file: a pipe nobody reads could fill up and block it.
    guard let log = tmpfile() else { fail("cannot create a temporary file") }
    signal(SIGINT) { _ in stopRequested = 1 }
    signal(SIGTERM) { _ in stopRequested = 1 }
    signal(SIGPIPE, SIG_IGN)
    var actions: posix_spawn_file_actions_t?
    posix_spawn_file_actions_init(&actions)
    posix_spawn_file_actions_adddup2(&actions, fileno(log), 1)
    posix_spawn_file_actions_adddup2(&actions, fileno(log), 2)
    var argv = args.map { strdup($0) }
    argv.append(nil)
    var pid: pid_t = 0
    // Not Process, which would move it out of this program's process group, the one the core kills.
    let rc = posix_spawnp(&pid, "ffmpeg", &actions, nil, argv, environ)
    if rc == ENOENT { fail("screen recording needs ffmpeg (brew install ffmpeg) on the config's `path`") }
    if rc != 0 { fail("cannot run ffmpeg: \(String(cString: strerror(rc)))") }

    let begun = ContinuousClock.now
    var started = false
    var stopping: ContinuousClock.Instant?
    var status: Int32 = 0
    while waitpid(pid, &status, WNOHANG) == 0 {
        var info = stat()
        if !started, stat(path, &info) == 0, info.st_size > 0 {
            started = true
            // When whoever asked has gone, nobody else knows of this recording.
            if write(1, "started\n", 8) != 8 { stopRequested = 1 }
        }
        // Without Screen Recording, macOS holds ffmpeg at the permission check (and asks again) without failing it, so
        // no file appears: stop it rather than leave it waiting.
        let held = !started && begun.duration(to: .now) > .seconds(6)
        let stuck = stopping.map { $0.duration(to: .now) > .seconds(20) } ?? false
        if held || stuck {
            kill(pid, SIGKILL)
            waitpid(pid, &status, 0)
            fail(held ? needs : "the recorder didn't stop and was killed")
        }
        if stopRequested != 0, stopping == nil {
            kill(pid, SIGINT) // ffmpeg finishes the file
            stopping = .now
        }
        usleep(50_000)
    }
    rewind(log)
    let said = String(decoding: FileHandle(fileDescriptor: fileno(log)).readDataToEndOfFile(), as: UTF8.self)
    let why = said.split(separator: "\n").last { !$0.contains("NSKVO") } ?? ""
    if !started { fail("\(needs) \(why)") }
    // The core reads the last line when the file turns out empty.
    if !why.isEmpty { FileHandle.standardError.write(Data((why + "\n").utf8)) }
}

let args = Array(CommandLine.arguments.dropFirst())
switch (args.first, args.count) {
case ("info", 1):
    printJSON(["commands": ["windows", "screenshot", "record", "say"],
               "recordingExt": "mov", "recordingDir": "~/Movies/Zora"] as [String: Any])
case ("windows", 1):
    printJSON(windows())
case ("screenshot", 2):
    // The shutter sound is the feedback: Zora doesn't speak a quick success.
    // Shown only when it fails.
    FileHandle.standardError.write(Data((needs + " ").utf8))
    become(["/usr/sbin/screencapture", args[1]])
case ("record", 3):
    guard let seconds = Int(args[2]) else { fail("not a number of seconds: \(args[2])") }
    record(args[1], seconds)
case ("say", 1):
    become(["/usr/bin/say", "-f", "-"])
default:
    fail("usage: zora-platform info|windows|screenshot <path>|record <path> <seconds>|say")
}

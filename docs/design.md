# Zora design (v2): cross-platform core with native plugins

v1 was a macOS-only Swift build. v2 keeps all of its behaviour and safety rules and moves the logic into a cross-platform Rust core. **Gates** are checks that need real hardware or a desktop session before release.

## Goal

Zora is an always-on background service that does two things:

1. **Rolling transcript.** It keeps a rolling local transcript of everything the microphone hears (default: the last 4 hours, as text only).
2. **Voice commands.** It runs commands spoken between "Hey Zora" and "Do it Zora" on a configurable AI harness. Claude Code, Codex and Pi are built in, and any other agent is a custom command (argv). Results are reported through notifications, because the user is usually mid-conversation.

Constraints:

- **Platforms.** macOS first (it's where development happens now); Linux (Ubuntu, Fedora, Arch) is the daily target. Most code is cross-platform. Speech, dictation detection and notifications are native **plugins**.
- **Small footprint.** We budget the whole system: the core, the plugins, and the speech services they use.
- **Dictation wins.** Push-to-talk dictation (TypeWhisper on macOS; whatever tool is configured on Linux) must not trigger commands. Detection is a heuristic, and it **fails closed**: when in doubt, nothing runs.
- **Local processing.** Audio never leaves the speech plugin and is never stored. Command text leaves the machine only through the configured harness.

## Components

```
                ┌──────────────────────── zorad (Rust) ────────────────────────┐
plugin(s) ──JSON lines──► PluginHost ──► InputQueue (ordered, bounded) ──► Coordinator
  transcript / dictation /   (generation, seq,     dictation never dropped,      │ detector, suppression,
  notify                      bounds, supervision)  loss markers → gap            │ coverage, hold-back + sync barrier
                                                                                  ├─► Store (SQLite)
                                                                                  ├─► Dispatcher ─► Guard ─► Gate ─► harness
                                                                                  └─► NotifierHub ─► notify plugins / log
                └──────────────────────────────────────────────────────────────┘
```

### Core (`crates/zora-core`, Rust): platform-neutral, no native dependencies beyond SQLite

- **Detector.** Token units keep their original text, so prompts are sliced exactly at the phrase boundaries. Phrases are configurable. Limits (length, duration, gap between segments) are checked when a command is emitted. A 1 s tick drives expiry.
- **Suppression.**
  - Tracks dictation intervals and **unknown intervals**. Unknown covers stalls, a missing heartbeat, an unhealthy monitor and plugin restarts.
  - Tracks **coverageStart**: the first healthy complete snapshot of the current dictation generation.
  - A segment reaches the detector only if `start − pad − 1 s ≥ max(coverageStart, retainedHistoryStart)`. Otherwise it is stored but never matched, and any open capture is aborted.
  - History is pruned beyond `max(captureTimeout + holdBack + 2·pad + 60 s, 600 s)`, and never at or after the start of an open or pending capture.
- **Coordinator.**
  - The single owner of policy state. It receives everything in order through the `InputQueue`.
  - After the end phrase, it holds the command back (default 1.5 s), using a wake delivered through the same queue. It then sends a `sync` barrier to the dictation plugin (see [protocol](protocol.md)) and releases the command only on a clean `synced` reply.
  - Shutdown closes admission first.
- **InputQueue.** Dictation and control events are never dropped. Transcript events and ticks are capped; a dropped transcript event leaves a loss marker at its position, which becomes a gap.
- **Store.**
  - SQLite in WAL mode, with the same schema as v1 plus job-ownership columns. Writes are batched, retention covers both tables, and secure_delete is on.
  - A read-only mode for CLI queries.
  - Paths: `~/Library/Application Support/Zora/zora.sqlite` (macOS) or `$XDG_STATE_HOME/zora/zora.sqlite` (Linux), with `0700`/`0600` permissions. On Windows the store and the pause file live in `%LOCALAPPDATA%\Zora` and get no mode of their own: they inherit the user profile's ACL, which grants only the user, SYSTEM and Administrators.
- **Config.** YAML (`~/.config/zora/config.yaml` on macOS and Linux, `%APPDATA%\Zora\config.yaml` on Windows), or JSON as in v1 when the file ends in `.json`; a lone `config.json` from v1 is still found. The `path` setting is `;`-separated on Windows. It adds a `plugins` section. Validation rejects permission-bypass flags anywhere in a harness's argv, including `allowedTools`.
- **Harness.** argv with `{prompt}` passed as a single argument and no shell. On Windows a batch file never receives the prompt, because cmd.exe would parse it again: an npm shim such as `claude.cmd` is replaced by the `node` script or `.exe` it starts, and any other `.cmd`/`.bat` is refused. Claude's JSON output is summarized; the permission-mode allowlist applies. With `context.enabled`, the core puts what it sees (windows on screen, latest captures, other jobs, recent speech) in front of the prompt for the agents it knows and in `ZORA_CONTEXT` for every harness, so an agent doesn't spend model turns looking around.

### Daemon (`crates/zorad`, Rust): tokio current-thread runtime, plugin host, jobs, CLI

- **Plugin host.** Implements [protocol.md](protocol.md): handshake and clock check, generations, seq, 64 KiB lines, a 1 MiB queue per plugin, restart with backoff, heartbeat lease, and a 4 KiB/s stderr cap. Raw frames are never logged.
- **Jobs: guard and gate** (so jobs never survive the core).
  1. The core starts `zorad __guard` for each job in its own process group, with a liveness pipe.
  2. The guard starts `zorad __gate` in a new process group, where `pgid` is the gate's pid. The gate blocks on a go-pipe.
  3. The guard reports `{guard_pid, guard_start, job_pgid, gate_start}`. The core commits the job row (with `boot_id`) and acknowledges. Only then does the guard write *go*, and the gate execs the harness (same pid and pgid).
  4. With no acknowledgement within 5 s, the guard kills the gate and nothing ever ran.
  - The guard waits for the leader to exit, a cancel, or liveness EOF. In every case it reaps the whole group (TERM, grace period, KILL, then poll `kill(−pgid, 0) == ESRCH`), reports `cleaned`, and exits.
  - If a guard dies without reporting `cleaned`, the core keeps the workspace reserved and cleans the recorded group itself. If that cleanup fails, admission closes globally and Zora reports it as degraded.
  - **Startup recovery,** for each non-final job:
    - a different `boot_id` → mark it interrupted
    - the guard is alive with a matching start time → wait up to 15 s
    - the group is empty → mark it interrupted
    - the leader's pid equals the pgid and its start time matches the gate's → clean the group
    - otherwise → **don't signal anything**; admission stays closed and a degraded notification names the pgid (`zorad jobs clear <id>` after a manual check)
  - Linux also runs under a systemd user unit with `KillMode=control-group`.
  - `zorad jobs cancel` only makes a request; the guard is the one that signals its job. On Unix the request is a marker file `cancel/<id>` beside the store, created exclusively without following links in a 0700 folder (an existing one means already requested); on Windows a named event. The guard polls for it every 100 ms and when Go arrives: while the job is still held it is never released (killed at the gate, recorded cancelled); once released, the guard TERMs its group, waits the grace period, KILLs, and records cancelled,. The core also checks for the request every 500 ms (and hears `cancelling` from the guard), and then arms the same bounded cleanup deadline as for its own cancel; a guard that stops reacting is killed when it expires, the job group is cleaned only with verified identity, and the job is recorded as cancelled once that cleanup is verified. Only when the guard is proven gone (no such pid, or that pid now has another start time; a recorded start time of 0 proves nothing) does the CLI TERM a verified group itself, as before; if the guard can't be identified, nothing is signalled. The CLI prints "cancellation requested". Markers are removed when the core finalizes a job, when recovery does, and on `jobs clear`; recovery also removes markers of jobs that are not live, but only regular files named as canonical UUIDv4 job ids, in a folder Zora made: it holds an ownership file written when `jobs cancel` created it, is owned by the user with mode 0700, and is opened with `O_DIRECTORY|O_NOFOLLOW`; files are removed relative to that descriptor.
  - **Windows** has no process groups and no exec, so a Job Object takes the group's place:
    - The guard creates a job named `Local\zora-job-<job id>` with `KILL_ON_JOB_CLOSE`, then creates the harness *suspended and already inside it* (`CreateProcessW` with `PROC_THREAD_ATTRIBUTE_JOB_LIST`), in a new console process group, inheriting only its three standard handles (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`). On *go* it resumes the primary thread (a suspend count other than 1 is a launch failure: the job is terminated and reported failed); without *go* it terminates the job. No instruction of the harness runs outside the job, and everything it starts joins it (no breakaway). There is no gate process.
    - TERM is Ctrl+Break to the harness's process group (guard and harness share the guard's windowless console, created with `CREATE_NO_WINDOW`; an e2e test checks that it arrives). If Ctrl+Break can't be sent, the job is terminated at once. KILL is `TerminateJobObject`. "The group is empty" means the job's active process count is 0.
    - The guard holds the only handle to the job. When the guard dies, Windows kills the job, so a killed core and a killed guard both end the harness.
    - Job names are per Windows session, so `boot_id` records the kernel's boot counter and the session (`<BootId>|s<session>`). Recovery in the same session opens the job by name: missing means nothing is left (the name is unique to the job, so no pid or start-time check is needed). A job from another boot is interrupted. A job from another session of the same boot can't be seen from here, so it is **not** treated as gone: admission stays closed until it is checked and cleared.
    - Each plugin is created suspended inside its own unnamed job, then resumed. Stopping a plugin terminates its job (it already got `stop`; Ctrl+Break can't reach its console).
    - The core stops in order on Ctrl+C, Ctrl+Break and console close, as on SIGINT/SIGTERM. The guard ignores all three.
    - **Trust boundary.** Containment covers lifetime, not isolation: a Job Object is not a sandbox. Any process of the same user, including the harness itself, can open the named job (or the cancel event), and a harness that keeps a handle to its own job defeats kill-on-close if the guard and the core both die; recovery still terminates the job by name. Harnesses are trusted to the same degree as on Unix, where they could equally leave their process group.
- **Front: lanes, talk and one voice** (`front.rs`, `voice.rs`, `talk.rs`, `status.rs`). A released command is
  handled in this order: status and "stop <agent>" without a model; "answer me" to the tool-free talk agent; an
  action to the desktop helper; then a worker. Workers hold a slot per workspace; the desktop helper and the talk
  agent each hold a lane slot of their own (`jobs.rs` `Lane`), still under the guard and gate, so neither waits
  behind a worker. Only the person hands work over: a worker command during a conversation carries the replies the
  person heard, and is refused while a reply is still unheard. One queue owns speaking; segments overlapping Zora's
  speech plus a 1 s tail are dropped before storage and detection. See [development.md → Active
  listening](development.md#active-listening).
- **CLI:** `zorad`; the commands are in [development.md → Command line](development.md#command-line). On macOS, `setup` and `install` belong to the app (permissions, speech model, `SMAppService`).

### Plugins

| Plugin | OS | Language | Capabilities | Notes |
|---|---|---|---|---|
| `zora-macos` (= `Zora.app` main) | macOS 26+ | Swift | transcript, dictation, notify | SpeechAnalyzer + SpeechDetector; CoreAudio process objects; UserNotifications. It spawns `zorad --attached-plugin` (fds 3/4) and restarts it with backoff. Keeps the v1 identity: signed bundle, `NSMicrophoneUsageDescription`, `SMAppService.agent` called by the same app. |
| `zora-dictation` (was `pipewire-dictation`) | Linux | Rust (native `pipewire` crate), `crates/zora-linux` | dictation | Binds every node; matching input-stream nodes (`application.process.binary` / `application.name` / `application.id` from config) count as dictating while their node state is running. A core `sync` round trip is the complete snapshot (initial, every second, and for each `sync`). Handles removal and reconnection. Applications using pipewire-pulse are covered; a pure PulseAudio server or direct ALSA is unsupported (health unknown). |
| `zora-acdc` | macOS, Linux | Rust (`zorad` package, std-only HTTP to loopback) | notify | Puts each voice command on the local ACDC task board as a task and moves it with the job. Uses the notify message's `job` field. |
| `zora-win-dictation` | Windows | Rust (`windows` crate, WASAPI) | dictation | Event-driven: `IMMNotificationClient`, `IAudioSessionNotification` per capture endpoint (registered before enumeration), `IAudioSessionEvents` per session. An active session of a `dictation.windowsApps` process, or of one that can't be identified (including a multi-process session), is dictation. A 250 ms snapshot reconciles; any disagreement, missed registration, callback failure, out-of-order event or device change makes the interval unknown. Off unless `dictation.windowsExperimental` is set (health unknown, so no command runs): delivery of every callback before a `sync` can't be proven. Untested on hardware (a gate). |
| `zora-tray` | Windows | Rust (Win32) | notify | Notification-area icon, the same menu as macOS and Linux, notifications as balloons (toasts on Windows 10/11). Changes only through `zorad pause/resume/settings`. |
| `zora-desktop` (was `freedesktop-notify`) | Linux | Rust (`zbus` + `ksni` on tokio), `crates/zora-linux` | notify | `org.freedesktop.Notifications`, plus the StatusNotifierItem tray with the macOS menu. Spawned by `zorad` like any plugin, so it gets `start`/`listening` and every event over the protocol; changes go through `zorad pause/resume/settings`. |
| `zora-listen` (was `local-stt`) | Linux, Windows (file mode everywhere) | Rust, `crates/zora-listen` on `crates/zora-plugin` | transcript | cpal with its PipeWire backend (WASAPI on Windows; cpal ≥ 0.18), plus **sherpa-onnx streaming Zipformer `sherpa-onnx-streaming-zipformer-en-20M-2023-02-17` int8**, 1 thread, native endpointing. Times are anchored to captured samples. Silero gating and whisper.cpp are only added if measurements justify them. |

**`zora-platform`** is the other OS-specific part: one program per OS (Swift in `Zora.app`, Rust in `crates/zora-linux`) that lists windows, captures the screen and speaks. The core runs it per request instead of linking OS code, so `zorad` has no idea which desktop it is on; [protocol.md](protocol.md#zora-platform) has its commands. It is a program and not a plugin capability because `zorad screenshot` and `zorad record` run outside the daemon, from a job.

### Migration from v1

The Swift v1 core was removed once the Rust core passed the shared golden-fixture suite (`fixtures/behavior/*.json`: input events, including Unicode, dictation, unknown intervals, gaps and ticks, with the expected outputs). The config and database formats are unchanged, so v1 config files still load.

## Gates

| Area | Gate |
|---|---|
| macOS | Launch-at-login TCC and notification identity through `SMAppService`; real TypeWhisper dictation; sleep/wake; whole-system power. |
| Linux, on the user's machine | Live mic coexistence with the dictation tool; observing that tool's PipeWire stream behaviour (idle, push-to-talk, release, persistent streams); notifications and the tray icon/menu/Settings dialogs on the real desktop (GNOME with AppIndicator, KDE); the systemd user unit across login, including the tray appearing when the service starts before the desktop; suspend/resume; a USB microphone unplugged and replugged. |
| Linux STT targets | Idle CPU < 3% of one core, RSS < 150 MB, end phrase to dispatch < 4 s, plus missed/false command rates on a fixture set. |
| Jobs | SIGKILL the core mid-job (and after the leader has exited, with a TERM-ignoring descendant still alive): the descendant must be dead before the next dispatch. |
| Windows | Ctrl+Break reaching a real `claude.exe`, and Claude Code installed with npm (through its `claude.cmd` shim); console close and logoff while a job runs; the tray app as the attached plugin. CI only lints and builds, on Linux and macOS: run the test suite on Windows for job containment, recovery and plugin cleanup. |

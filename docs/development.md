# Developing Zora

Zora is two programs. `zorad` is the core, written in Rust: it holds all the logic (command detection, dictation
suppression, the transcript store, running jobs). Plugins are native programs that do what only the operating
system can: listen to the microphone, transcribe, watch for dictation apps, and show notifications. They talk to
the core over a small [JSON-lines protocol](protocol.md). On macOS the plugin is `Zora.app` itself, which also owns
the menu-bar icon. For the rest (the windows on screen, screenshots, recordings, speaking) the core runs
`zora-platform`, a program each OS has its own version of; see [Adding an operating system](#adding-an-operating-system). [design.md](design.md) explains the architecture and the decisions behind it.

## Layout

| Path | What |
|---|---|
| `crates/zora-core` | Platform-neutral logic: detector, dictation suppression, coordinator, store, config, harness argv |
| `crates/zorad` | Daemon and CLI: plugin host, job guard/gate, recovery, pause state. `zora-script-plugin` is a reference plugin. |
| `crates/zora-plugin` | The plugin side of the protocol, shared by native plugins: framing, the microphone gate, the listening engine, dictation health rules, the tray model. No OS APIs. |
| `crates/zora-listen` | The speech plugin `zora-listen` (Linux and Windows; its file mode builds everywhere). A crate of its own so only it links the ONNX runtime. |
| `crates/zora-linux` | The other Linux plugins: `zora-dictation` (PipeWire) and `zora-desktop` (notifications and tray), and `zora-platform` |
| `crates/zora-windows` | The Windows plugins: `zora-win-dictation` (WASAPI) and `zora-tray` (notifications and tray) |
| `Sources/ZoraMac`, `Sources/zora` | macOS plugin (Swift): SpeechAnalyzer, CoreAudio dictation monitor, notifications, menu bar and Settings window. This is `Zora.app`'s main executable. |
| `Sources/zora-platform` | `zora-platform` for macOS |
| `fixtures/behavior` | Golden behaviour fixtures: transcript and dictation events in, expected commands out |
| `packaging/macos`, `packaging/linux`, `packaging/windows` | App bundle and signing; systemd user unit, installer and example config; Windows installer |

## Build and test

```bash
cargo test --workspace     # golden fixtures, core units, end-to-end tests with the reference plugin
swift build                # the macOS app (Swift); its logic lives in the Rust core and is tested there
docker run --rm --init --platform linux/arm64 -v "$PWD":/src:ro -w /src rust:1.98 bash -c \
  'apt-get update && apt-get install -y pkg-config clang libclang-dev libasound2-dev libpipewire-0.3-dev \
   && cp -r /src /w && cd /w && cargo test --workspace'        # the Rust suite on Linux, with the Linux plugins
packaging/macos/bundle.sh --install                            # build, sign and install Zora.app
task install                                                   # auto-detect OS (Linux, macOS, Windows) and install
task uninstall                                                 # auto-detect OS and uninstall (keeps config/models/state)
task uninstall:purge                                           # uninstall and remove config, models and state
```

`Taskfile.yml` provides `task install`, `task uninstall`, and `task uninstall:purge` wrappers that detect the
current OS and run the platform scripts under `packaging/{linux,macos,windows}/`.

A source build needs Xcode 26, Rust 1.89 or later, and an "Apple Development" signing certificate (Xcode creates
one for free with any Apple ID under Xcode → Settings → Accounts). `bundle.sh --install` installs to
`~/Applications`; run `~/Applications/Zora.app/Contents/MacOS/zora setup` afterwards.

`Zora.app` starts the core itself (`Contents/MacOS/zorad`), so microphone and notification permissions stay with
the app's identity. `ZORA_SIGN_IDENTITY` picks the signing identity; the default is the first "Apple Development"
one. An ad-hoc signature would lose the microphone permission on every rebuild.

## Adding an operating system

The core stays as it is, apart from what has to work before any plugin runs: starting and stopping processes, the
monotonic clock and the default folders (`crates/zorad/src/os*.rs`, `clock.rs`, `config.rs`, `service.rs`). A new OS,
or a new desktop on Linux, brings:

1. **Plugins** for `transcript`, `dictation` and `notify`. `crates/zora-plugin` has the shared half, and `zora-listen`
   may already work.
2. **`zora-platform`** beside `zorad`, with the commands in [protocol.md](protocol.md#zora-platform). It can start
   small: Zora does without what `info` doesn't list. Another Linux desktop goes into the existing
   `crates/zora-linux` one.
   On Windows, `zorad record` and `zorad screenshot` first need the Windows half of `crates/zorad/src/tools.rs`,
   which uses Unix signals and file modes; macOS and Linux share it.
3. **Packaging** that puts them next to `zorad`.

`ZORA_PLATFORM=<program>` replaces `zora-platform`, for tests and for a `zorad` run from the build folder:
`ZORA_PLATFORM=.build/debug/zora-platform target/debug/zorad context`.

## Releases

Pushing a tag `v<version>` that matches the Cargo workspace version runs `.github/workflows/release.yml`:

1. **build** compiles an unsigned Zora.app. It has no secrets.
2. **sign** runs in the `release` environment, which holds the secrets. It signs the app with the Developer ID
   certificate, notarizes and staples the app and `Zora-<version>.dmg`, and checks the app inside the dmg with
   Gatekeeper.
3. **publish** checks that the tag still points at the built commit, then creates a **draft** GitHub release with
   the dmg and its SHA-256. Check it, then publish it.

Secrets of the `release` environment:

| Secret | What |
|---|---|
| `MACOS_CERT_P12` | The "Developer ID Application" certificate and its private key, exported as .p12 and base64-encoded |
| `MACOS_CERT_PASSWORD` | The .p12 export password |
| `NOTARY_KEY` | Contents of an App Store Connect API key (`AuthKey_<id>.p8`) with the Developer role |
| `NOTARY_KEY_ID`, `NOTARY_ISSUER` | That key's ID and the issuer ID shown on App Store Connect → Users and Access → Integrations |

Anyone who can push a `v*` tag can run the signing job, and it runs scripts from the tagged commit. So two
repository settings keep the secrets safe: the `release` environment is limited to `v*` tags and waits for the
maintainer's approval (Settings → Environments → release), and the "Protect release tags" ruleset lets only admins
create, move or delete `v*` tags. Approve the signing job only for a tag you pushed yourself.

### Making a release

An agent can do the whole release by following these steps; the two approvals stay with the maintainer.

1. **Check `main`.** Work on a clean `main`, updated with `git pull --ff-only && git fetch --tags`. The latest CI run on `main` must have passed
   (`gh run list --branch main --workflow CI --limit 1`). If it failed, stop and report it.
2. **Pick the version.** List the changes with `git log $(git describe --tags --abbrev=0)..main --oneline`. Before
   1.0, any `feat` raises the minor version (0.2.0 → 0.3.0); only fixes raise the patch version (0.2.0 → 0.2.1).
   Confirm the version with the maintainer unless they named it.
3. **Bump it in a PR.** On a branch `release-v<version>`, set `version` under `[workspace.package]` in `Cargo.toml`,
   run `cargo update --workspace` so `Cargo.lock` follows, and check that `packaging/macos/version.sh` prints the
   new version. Commit `chore: release v<version>`, open a PR, wait for CI to pass, and ask the maintainer to merge.
4. **Tag the merge.** On the updated `main`, run `git tag v<version> && git push origin v<version>`. Never move,
   delete or re-push a tag that is already on GitHub; if a release goes wrong, fix it and release the next patch
   version.
5. **Wait for the approval.** Watch the Release run (`gh run watch`). When the `sign` job waits on the `release`
   environment, send the maintainer the run link and ask them to approve it. Never approve it yourself, for
   example through the `pending_deployments` API.
6. **Check the draft.** Once the run passes, download the assets into an empty temporary folder
   (`gh release download v<version>`) and check them: `shasum -a 256 -c Zora-<version>.dmg.sha256`,
   `xcrun stapler validate Zora-<version>.dmg`, and `spctl --assess --type open --context
   context:primary-signature -v Zora-<version>.dmg` must report "Notarized Developer ID".
7. **Write the notes.** Replace the generated notes with a short list of what users get, in the style of the
   v0.2.0 release: one line per user-visible change, nothing internal (`gh release edit v<version> --notes-file
   <file>`).
8. **Hand over.** Send the maintainer the draft's link. Publish only when they say so:
   `gh release edit v<version> --draft=false --latest`.

If a step fails, stop and report the failing step with its log (`gh run view <id> --log-failed`). In `sign`,
"No Developer ID identity in MACOS_CERT_P12" means the .p12 lacks its private key; a notarytool authentication
error means `NOTARY_KEY`, `NOTARY_KEY_ID` and `NOTARY_ISSUER` don't belong together, or the key lacks the
Developer role.

To build a release locally instead, store the notarization credentials once with
`xcrun notarytool store-credentials zora-notary --key <path.p8> --key-id <id> --issuer <issuer>`, then run
`ZORA_NOTARY_PROFILE=zora-notary packaging/macos/release.sh`. The dmg lands in `dist/`.

## Linux

Targets are Ubuntu 24.04 or newer, Fedora and Arch (Omarchy included), with PipeWire as the sound server (the default
on all of them). Three plugins
do the OS work; `zorad` starts them from the config's `"plugins"` map:

| Plugin | Capability | How |
|---|---|---|
| `zora-listen` | transcript | Microphone through cpal (PipeWire, or ALSA as a fallback); speech to text with sherpa-onnx's streaming Zipformer (`sherpa-onnx-streaming-zipformer-en-20M-2023-02-17`, int8, one thread, its own endpointing) by default, or any OpenAI-compatible `POST /v1/audio/transcriptions` server (such as Voxtype's local API or `whisper.cpp` server). Audio stays in memory and is never written to disk. |
| `zora-dictation` | dictation | Binds PipeWire nodes and watches capture streams (`Stream/Input/Audio`) whose `application.process.binary`, `application.name` or `application.id` equals a name in `dictation.linuxApps`. A stream in the running state means the app is dictating. |
| `zora-desktop` | notify | Desktop notifications (`org.freedesktop.Notifications` on the session bus) and the tray icon (StatusNotifierItem). |

### Build

```bash
# Ubuntu 24.04+
sudo apt install build-essential curl pkg-config clang libclang-dev libasound2-dev libpipewire-0.3-dev bzip2
# Fedora
sudo dnf install gcc gcc-c++ make curl pkgconf-pkg-config clang clang-devel alsa-lib-devel pipewire-devel bzip2
# Arch
sudo pacman -S --needed base-devel curl pkgconf clang alsa-lib pipewire bzip2
# Everywhere: Rust 1.89 or later (https://rustup.rs)
packaging/linux/install.sh          # builds, installs into ~/.local/bin, downloads the speech model, installs the unit
systemctl --user enable --now zora
```

The build downloads sherpa-onnx's prebuilt static library from its GitHub release (the `sherpa-onnx-sys` crate does
this), so it needs network access. Ubuntu 22.04 is too old: its PipeWire headers predate what cpal needs.

At run time the plugins need PipeWire with its session manager (WirePlumber), `curl` and `bzip2` for
`zora-listen setup`, and for the tray a desktop that shows StatusNotifierItem icons: KDE Plasma and most panels do;
on GNOME it needs the AppIndicator extension (preinstalled on Ubuntu; `gnome-shell-extension-appindicator` on Fedora and Arch, then log in again and turn it on).
The tray's Settings dialogs use `zenity` or `kdialog`; without either, the tray says which command to run instead.

The unit belongs to `graphical-session.target`, so Zora starts with the desktop session and stops at logout. The
desktop has to start that target, and export its variables to systemd first: GNOME, KDE Plasma and Omarchy do. Start
Zora from inside that session. After an update, `install.sh` moves an enabled unit to the current target;
`systemctl --user restart zora` then runs the new version.

### Ubuntu, Fedora and other portal desktops

GNOME and KDE Plasma let programs capture the screen only through the desktop portal, so there:

- **Screenshots and recordings** go through the portal. The desktop asks for permission, once or each time as it
  sees fit; for recordings it asks which monitor to share. You have 45 s to answer.
- **Recordings** are made by GStreamer, as `.webm` without sound. On Ubuntu:
  `sudo apt install gstreamer1.0-tools gstreamer1.0-plugins-good gstreamer1.0-pipewire`. On Fedora:
  `sudo dnf install gstreamer1 gstreamer1-plugins-good pipewire-gstreamer`.
- **Windows on screen** aren't in the [context](#context): the portal has no list of them.
- **Spoken replies** work via `zora-speak setup` (local Kokoro int8 neural TTS via `sherpa-onnx`, played through PipeWire) with `"speakReplies": true`.

### Omarchy

Running on real hardware (Arch / Omarchy, Hyprland, PipeWire): `systemd --user` service, PipeWire microphone capture
and pause/resume release, desktop notifications, spoken replies (`zora-speak`), and the Sonic Dawn bar widget are
verified (~0.1% idle CPU, ~9 MB RSS).

- **Dictation.** `omarchy default dictation` names the backend (Superwhisper, Voxtype or Hex). Run `zora-dictation
  watch`, dictate, and put the name it shows into `dictation.linuxApps`. If that stream also runs while you aren't
  dictating, the tool keeps the microphone open and Zora will never run a command; for Superwhisper, turn that off
  with `superwhisper audio set keepMicrophoneReady false`.
- **Screen.** Screenshots, recordings and the windows in the [context](#context) work through Hyprland; Omarchy
  already ships the programs they need.
- **Bar widget (Sonic Dawn).** Install the standalone Omarchy shell plugin from
  [laszukdawid/omarchy-zora](https://github.com/laszukdawid/omarchy-zora) with
  `omarchy plugin add https://github.com/laszukdawid/omarchy-zora.git --enable` (and update with
  `omarchy plugin update laszukdawid.zora`). A synced copy also lives in
  `packaging/linux/omarchy-plugin/laszukdawid.zora/` for local development.
  It watches `zora-desktop`'s `status.json` live: the sun sets below the horizon when paused, rises when listening,
  and ripples/sweeps the wave bars while capturing or running a command. Left-click opens a popup with a green/yellow
  **On/Paused** toggle, **Speak Replies** toggle, **Pause for 1 Hour**, live **Executions** and **Transcript** tabs,
  and **Restart Zora**; right-click toggles Pause/Resume, and `omarchy-shell laszukdawid.zora <action>` exposes IPC
  controls. Set `"tray": false` under `plugins.desktop.config` to hide the duplicate system tray icon while keeping
  desktop notifications.
- **Spoken replies.** Run `zora-speak setup` to download the local Kokoro int8 voice model (`~/.local/share/zora/models/kokoro-int8-en-v0_19`)
  and set `"speakReplies": true` in `~/.config/zora/config.json`. `zora-platform info` advertises `"say"` automatically once the model is installed.

### Config

`packaging/linux/config.json` is a complete starting config; `install.sh` copies it to `~/.config/zora/config.json`
(where `zorad` reads it) when there is none yet. It lists no dictation app, so no command runs until you name yours
or turn the monitor off (below).

```json
"dictation": { "linuxApps": [], "monitor": "plugin" },
"plugins": {
  "listen":    { "command": ["~/.local/bin/zora-listen"] },
  "dictation": { "command": ["~/.local/bin/zora-dictation"] },
  "desktop":   { "command": ["~/.local/bin/zora-desktop"] }
}
```

- The plugin named `desktop` gets the events listed under `notifications.desktop` (by default the same ones the
  macOS app shows). Its config takes `tray` and `notifications` (both default `true`), `statusFile` (path to the
  atomic JSON status snapshot used by external bar widgets; defaults to `$XDG_STATE_HOME/zora/status.json`, set
  `""` or `false` to disable), `zorad` (path to `zorad`,
  default: next to the plugin, then `PATH`) and `zoradConfig` (a `--config` path for the tray's `zorad` calls).
- `zora-listen` takes `backend` (`"sherpa"` by default, or `"openai"` — also auto-selected when `url` is set).
  For `"sherpa"`: `model` (a model directory; default `$XDG_DATA_HOME/zora/models/<model>`), `threads` (default
  1), `endpointSeconds` (silence that ends an utterance, default 1.0) and `partials` (live text for the early
  "listening" notice, default `true`).
  For `"openai"` (any server implementing `POST /v1/audio/transcriptions`, such as Voxtype's local API at
  `http://127.0.0.1:8573/v1/audio/transcriptions`, `whisper.cpp` server, or hosted OpenAI-compatible APIs):
  `url`, `model` (default `"whisper-1"`), optional `language`, optional `apiKeyEnv` or `apiKeyFile`,
  `endpointSeconds` (default 1.0), `vadThreshold` (minimum high-pass energy threshold, default 0.008, with adaptive ambient noise-floor tracking and sustain hysteresis), `maxUtteranceSeconds` (default 30), and
  `timeoutSeconds` (default 15).
- `linuxApps` names the program that actually records for your dictation tool, by process binary, application name
  or id. That is often not the tool itself: Nerd Dictation, for one, records through a helper such as `parec` by
  default. Run `zora-dictation watch`, dictate, and use the name it shows for the stream that turns running (a
  generic helper like `parec` also pauses Zora when anything else records with it, which is the safe direction).
  With no names listed, the monitor reports itself unhealthy and no command runs. Without a dictation tool, set
  `"dictation": {"monitor": "none"}` and drop the `dictation` plugin.

### How the pieces behave

- **Microphone.** `zora-listen` opens the microphone only after its model has loaded and the core has said
  `start` and then `listening: true`, closes it on a pause, and drops audio it has not transcribed yet (from the moment
  the pause arrives, before the device has finished closing; a result still being decoded is not sent). It also closes it when the
  core goes away (it is the core's child and exits when its input closes). Open, close and stop run in one thread in
  message order, so a late resume can never reopen it after a pause or a stop. One window remains: with cpal's
  PipeWire backend (and WASAPI on Windows, where `play()` queues `IAudioClient::Start` for cpal's worker thread),
  `play()` only queues the start, so a pause that arrives in that moment can find the device starting; a pause
  seen right after `play()` stops the stream at once. No audio from it is used (it belongs to a revoked epoch), and the stream is closed as soon as the mic
  thread handles the pause; the device is only briefly active.
- **Dictation monitor.** It reports a dictation stream starting or stopping as soon as PipeWire says so, so even a
  short one between two checks is suppressed. It fails closed: health is unknown until the first complete snapshot
  (a PipeWire core `sync` round trip that returns after every bound node has sent its state), when PipeWire is not
  running, when the connection drops or a round trip goes unanswered for 3 s (it reconnects every second), and when
  observations stall for more than 1.5 s. A node counts as unknown from its discovery until its properties show
  what it is; a capture stream that never names its app stays unknown for as long as it exists, so no command runs
  meanwhile. A running dictation stream that disappears, or was running when the connection dropped, is held:
  it still counts as capturing (with health unknown) until PipeWire shows its state again, the server turns out to
  have restarted, or 10 s pass. PipeWire also "removes" a node it merely hides from this client, and a stream
  that comes back, even under another name, is still the dictation stream. A pure PulseAudio or ALSA system is not supported and stays unknown, so
  no command runs there.
- **Gate: dictation must be visible.** A capture stream that PipeWire permissions (a portal or permission manager)
  hide from Zora can't be detected at all. The dictation tool must stay visible to the user's session.
- **Speech model.** `zora-listen setup` installs into `<models>/versions/` (marked as setup's own) and points
  `<models>/<model>` at the new version with one atomic link rename, holding a lock so only one setup runs at a time.
  Setup never deletes a version. `zora-listen prune` removes all but the current one from that directory (and
  nothing else); run it while Zora is stopped, since a starting plugin may be about to read an older version. A
  model directory placed at `<models>/<model>` by hand is used as it is; `setup --force` refuses to replace it.
- **Tray.** `zora-desktop` is a notify plugin that `zorad` starts, not a separate autostart program: the protocol
  already delivers the listening state and every event it shows, and the icon goes away with the service instead of
  claiming a state nobody reports. Its menu matches the macOS one (state, Pause Listening / Resume Listening, Pause
  for 1 Hour, Settings, the last five results, Restart Zora) and changes things only through `zorad pause`, `resume`
  and `settings set`. Unlike on macOS the tray can't close the microphone itself; the core passes a pause on within
  a second. Settings edits the names, the coding agent and the project folder; phrases are edited with
  `zorad settings set`.
- **Testing without a microphone.** `zora-listen --file x.wav` plays a WAV file as the microphone (in real time, so
  it goes through the same pause handling). `zora-listen transcribe x.wav` prints what the model hears.
  `--fake-stt <script>` (tests only) replaces the model: each stretch of sound becomes the next line of the script;
  `crates/zora-listen/tests/e2e_file.rs` runs `zorad` with it.

## Windows

The core (`zorad`) builds and passed its full test suite on Windows (windows-2025) during development.
The plugins are new and have so far only been compiled, not run on Windows. **Windows is experimental: no
voice command runs there by default.** The dictation monitor reports health unknown until you opt in with
`"dictation": {"windowsExperimental": true}` (or set `"monitor": "none"` if you use no dictation app). WASAPI
offers no way to prove that every session callback has been delivered when the core asks for a `sync`: the monitor
drains what has arrived and treats anything it can't account for as unknown, but a callback still in flight at that
moment can't be seen. Until that is verified on hardware, the safe default is to run no commands.

| Plugin | Capability | How |
|---|---|---|
| `zora-listen` | transcript | The same plugin as on Linux: cpal (WASAPI, the default microphone) and sherpa-onnx's streaming Zipformer. The model goes to `%LOCALAPPDATA%\Zora\models`; `zora-listen setup` needs the `curl.exe` and `tar.exe` that ship with Windows 10 and later. Links need privileges on Windows, so setup names the model version in use in `<model>.version` instead of linking it. |
| `zora-win-dictation` | dictation | Event-driven on WASAPI: it registers for endpoint changes, for new sessions on every capture endpoint (before enumerating them) and for each session's state changes, and reports dictation as the events arrive, so a capture that starts and stops between two checks is still seen. A session that is active and whose process image is named in `dictation.windowsApps` (by file name, with or without `.exe`, any case) means dictation; so does an active session whose process can't be identified, including one shared by several processes. Every 250 ms a snapshot reconciles: a session no event announced, a state the events didn't report, a device change, a failed registration or callback, or an event that arrives out of order makes the time since the last agreement unknown. Health is also unknown with no names configured, on any WASAPI error and after a stalled check. `zora-win-dictation watch` lists capture sessions so you can find the name to configure. |
| `zora-tray` | notify | The notification-area icon with the same menu as macOS and Linux (state, Pause/Resume Listening, Pause for 1 Hour, Settings → Names / Coding Agent / Project Folder, the last five results, Restart Zora) and notifications as balloons, which Windows 10 and 11 show as toasts. Changes go only through `zorad pause`, `resume` and `settings`. Restart Zora runs the scheduled task `\Zora\Zora` (option `task`). |

```powershell
cargo test --workspace -- --test-threads=4   # needs the MSVC build tools (bundled SQLite is compiled from C)
cargo run -p zorad -- run --dry-run
powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1
```

`install.ps1` builds the four programs (or takes them from `-From <folder>`), copies them to
`%LOCALAPPDATA%\Zora\bin`, writes `%APPDATA%\Zora\config.json` only if there is none, runs `zora-listen setup`
(`-NoModel` skips it) and registers a scheduled task `\Zora\Zora` that starts `zorad run` at logon without a console
window (`-NoTask` skips it). Running the task again stops the old instance first, which is how the tray restarts
Zora. The config lists no dictation app and no project folder: set both before Zora runs commands (the script
prints how). zorad's own log goes nowhere when started by the task; run `zorad run` in a terminal to see it. It never replaces a task of that name that starts something else, and never overwrites an existing config,
even one created while it runs.

**Gates (Windows, untested on hardware).** None of the Windows plugins has run on a real machine yet:
- the dictation monitor's events and reconciliation against a real dictation tool, a multi-process session, a
  headset plugged in or removed while dictating, and an audio service restart;
- `zora-listen` live capture, including the short window in which a pause arriving just as `play()` queues
  `IAudioClient::Start` can find the device starting (a pause seen right after `play()` stops it at once; cpal
  offers no hook to close it further);
- the tray's menu, balloons, settings dialogs and Restart, and `install.ps1` with its scheduled task.

What differs from Unix (details in [design.md](design.md)):

- Files: config in `%APPDATA%\Zora\config.json`, store and pause state in `%LOCALAPPDATA%\Zora`. They rely on
  the user profile's permissions instead of `0600`.
- Jobs run inside a named Job Object instead of a process group; Ctrl+Break stands in for SIGTERM.
- The `path` setting is `;`-separated. Its default looks in `~\.local\bin` (the native Claude Code installer),
  `%APPDATA%\npm`, Node.js, Git and the system folders. A batch file never receives the prompt: npm's
  `claude.cmd` is run as the `node` script it wraps, and other `.cmd`/`.bat` harnesses are refused.
- `zorad run --attached-plugin` talks the protocol on stdin/stdout instead of fds 3/4 (see
  [protocol.md](protocol.md)).
- The end-to-end tests use `zora-test-harness` in place of `/bin/sh` scripts. The escaped-pipe test is Unix-only:
  nothing can leave a Windows job.

To type-check the Windows code from macOS or Linux, use `rustup target add x86_64-pc-windows-msvc` and
`cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc`. Bundled SQLite needs a C compiler for
that target, so point `CC_x86_64_pc_windows_msvc` and `AR_x86_64_pc_windows_msvc` at a stub that only creates
its output file (nothing is linked).

## Command line

| Command | What it does |
|---|---|
| `zorad status` | Config problems, listening state, store location, jobs that need attention |
| `zorad pause [30m]` / `zorad resume` | Turn listening off (until resumed, or for 1 minute to a week) and on again |
| `zorad names [add\|remove <name>]` | List or change the names Zora answers to |
| `zorad settings [set '<json>']` | Read or change the settings the menu bar edits (`wakeNames`, `phrases`, `voice`, `harness`, `customCommand`, `workspace`) |
| `zorad transcript --since 30m [--last N] [--json]` | Print the stored transcript (the newest N lines with `--last`) |
| `zorad commands [--since 4h] [--json]` | Voice commands and their jobs, never the transcript |
| `zorad jobs [cancel\|clear <id>]` | List unfinished jobs; cancel a running one; clear one after checking it by hand |
| `zorad screenshot`, `zorad record start\|stop\|status`, `zorad context` (macOS, Linux) | The tools jobs call back into, and the context a command would carry; see [Capabilities](#capabilities) and [Context](#context) |
| `zorad simulate script.txt` | Feed a scripted transcript through the command logic (dry run) |
| `zora setup [--project <dir>]` (macOS) | Permissions, speech model, config and project folder |
| `zora status` (macOS) | Permissions, speech model, login item, dictation monitor |
| `zorad voice [setup\|enroll\|status\|score\|record\|forget]` (Linux, Windows) | [Owner voice](#owner-voice-experimental): calibrate who is `me` vs `them`, inspect status, score recordings, or delete the voiceprint |
| `zora voice enroll\|record\|score\|status\|forget` (macOS) | [Owner voice](#owner-voice-experimental) (macOS) |
| `zora install` / `uninstall` (macOS) | Start Zora at login, or stop doing so |

On macOS both live in `Zora.app/Contents/MacOS/`: `/Applications` for a release, `~/Applications` for a
`bundle.sh --install` build.

`zorad run` exits with status 78 (`EX_CONFIG`) when the config is invalid. Supervisors must not restart it in a
loop: the macOS app shows "needs setup" in the menu bar and starts the core again once `zorad settings` reports no
problems, and the systemd unit sets `RestartPreventExitStatus=78`.

The menu bar on every platform should go through `zorad` (`pause`, `resume`, `settings`) rather than edit files
itself, so validation and the pause rules live in one place. The running core picks up changes within a second.

`zorad settings set` and `zorad names add|remove` change only the keys they set, in the file's own format: other
keys, including ones this version doesn't know, are kept. They hold an exclusive lock on `config.yaml.lock` (next
to the config) from reading the file to replacing it, so two writers never lose each other's change. Writing the default config on first run takes the same lock. An editor
that shows the settings before saving sends the values it loaded for the fields it changes under `expect`:

```json
{"wakeNames": ["zora", "jarvis"], "expect": {"wakeNames": ["zora", "nova"]}}
```

`expect` takes `wakeNames`, `phrases` (any of `start`, `end`, `cancel`), `workspace` and `harness`, compared
exactly with the values `zorad settings` printed. Send `harness` with every workspace change
(`{"workspace": "~/p", "expect": {"harness": "claude", "workspace": "~/old"}}`): the workspace belongs to the
default harness, and if that changed since loading, the edit would land on another one. If the file now holds something else for any of them (a hand edit, another
window), nothing is saved and the command exits with status 3, naming the fields; reload and let the user retry.
Status 2 means the change was invalid (the problems are on stderr), 1 that the file couldn't be read or written.

## Pause

`zorad pause` writes `pause.json` next to the transcript store; `zorad resume` deletes it. The core checks it once a
second and tells the plugins (`start` and `listening` messages in [protocol.md](protocol.md)). While paused:

- the speech plugin (`Zora.app` on macOS, `zora-listen` on Linux) releases the microphone and throws away audio it
  had not transcribed yet,
- the core drops any transcript text that still arrives, and anything that started before the last resume,
- an open capture ends; a command already completed before the pause still runs.

The speech plugin confirms that its microphone is closed (`mic` in the protocol). The core waits up to 5 s for that,
then tells the trays whether the pause is confirmed: they show "Pausing…" meanwhile and "Pause not confirmed" if a
plugin didn't answer. A spawned speech plugin that doesn't confirm, or that can't (one written before the
`listening` capability), is stopped until listening resumes, and a `degraded` notification names it.

A file that can't be read counts as paused, so a damaged file never turns the microphone back on. The menu's
**Pause** also closes the microphone at once, before the core has seen the file, and the macOS app keeps the
microphone closed whenever the core is not running.

## Names and phrases

Zora answers to several names, so anyone can pick one they can say comfortably. The defaults are `zora` and `nova`.
Phrases use the word "zora" as the name slot, so `"hey zora"` and `"do it zora"` cover every listed name. Each name
also matches its sound-alikes (for "zora": "zara", "zura", "sora"), because speech engines rarely spell made-up names
the same way twice. A name must be one word of at least 3 letters.

**Carrying on the conversation.** When a job finishes, Zora listens for the next turn for `capture.followUpSeconds`
(default 120). With `speakReplies` on, the window opens once Zora has finished saying the reply. In that window the
shorter `phrases.followUpStart` ("Zora", "Hey") start a turn and `phrases.followUpEnd` ("Do it") ends it, as well as
the usual phrases: "Zora, the Stribog one. Do it." A command captured in the window is a follow-up: it goes back to
the agent that gave the reply, in the same session (see [Choosing the agent](#choosing-the-agent)). The job it
answers is fixed when the capture starts, so another job finishing meanwhile can't take the reply. One turn closes
the window; its job's result opens it again. Speech from before the job finished can't start a turn.
`followUpSeconds: 0` turns the window off; like `holdBackSeconds`, it takes effect after a restart.

**Asking instead of acting.** Ending with `phrases.answerEnd` ("answer me", "answer me Zora") instead of "do it"
asks for a reply, not an action: "Hey Zora, what's on my calendar? Answer me." or, in the window, "Zora, why that
one? Answer me." The turn is read-only: Claude runs in `plan` permission mode, Pi with only the `read` tool, Codex
with the `read-only` sandbox, and Antigravity (`agy`) in `plan` mode. A custom harness gets `ZORA_ANSWER=1` and must keep to it itself. With `talk` on, an
answer turn that doesn't name an agent goes to the talk agent instead (see [Active listening](#active-listening)).

## Choosing the agent

Zora is the interface; the agents do the work with their own tools and accounts. A command goes to
`defaultHarness`, unless it names another harness: "Hey Zora, ask Claude to tell Arlo I'm late, do it Zora",
"use Pi to …", or "Claude, …" (the name opens the command and has a comma after it). The name is taken off the
command. Each harness answers to `names`; by default `claude` to "Claude", `codex` to "Codex" (and "codecs"), `pi`
to "Pi" (and "pie"), `agy` to "Antigravity" (and "agy", "agi"), and an `argv` harness to none.

Every command runs in a session. A new command starts one; a follow-up continues the session of the job it
answers, on that job's agent. Naming another agent in the window starts a new session there.

| Harness | New session | Follow-up |
|---|---|---|
| `claude` | `--session-id <id>` | `--resume <id>` |
| `pi` | `--session-id <id>` | `--session-id <id>` |
| `codex` | a new `exec` | a new `exec` (no resume yet) |
| `agy` | a new `agy -p` | a new `agy -p` |
| `argv` | `ZORA_SESSION=<id>` | `ZORA_SESSION=<id>`, `ZORA_FOLLOW_UP=1` |

**Speaking.** `speakReplies: true` (macOS, and Linux via `zora-speak`) has Zora say the reply and tells Claude and Pi that it will be
read aloud (`ZORA_SPEAKS=1` for a custom harness). Failures are always said. A success that took under a second
isn't: it shows on screen (an app in front, a window moved), and that's the reply. Markdown, links and file paths
are left out of what's said. Everything Zora says goes through one queue; see [One voice](#one-voice).

## Configuration

Config lives at `~/.config/zora/config.yaml`. A file ending in `.json` is read as JSON, and a v1 `config.json` is
still found when there is no `config.yaml` beside it. Missing keys fall back to defaults. Names, phrases, capture
limits, `voice`, the harnesses, `speakReplies`, `context`, `desktopLane` and `talk` apply live; everything else needs a
restart. `zorad settings set` and
`zorad names` rewrite the file, which drops YAML comments.

```yaml
locale: en-US
wakeNames: [zora, nova]
retentionHours: 4
phrases:
  start: [hey zora]
  end: [do it zora, zora do it]
  cancel: [zora cancel, never mind zora]
  followUpStart: [zora, hey]
  followUpEnd: [do it]
  answerEnd: [answer me zora, answer me]
  direct: [zora stop recording, stop recording zora, zora status, status zora]
capture: {holdBackSeconds: 1.5, followUpSeconds: 120, timeoutSeconds: 180, maxGapSeconds: 30, maxChars: 4000}
dictation:
  bundleIDs: [com.typewhisper.mac]
  linuxApps: [my-dictation-tool]
  windowsApps: [MyDictation.exe]
  windowsExperimental: false
  padSeconds: 1
  monitor: plugin
voice: {commands: anyone, threshold: 0.5, blockWhilePlaying: true}
defaultHarness: pi
speakReplies: true
harnesses:
  claude: {type: claude, workspace: ~/projects/some-repo, permissionMode: acceptEdits}
  codex: {type: codex, workspace: ~/projects/some-repo}
  pi: {type: pi, workspace: ~/projects/some-repo, extraArgs: [--model, sonnet], names: [pi, pie]}
  agy: {type: agy, workspace: ~/projects/some-repo, extraArgs: [--mode, accept-edits]}
  custom: {type: argv, workspace: ~/projects/some-repo, executable: opencode, args: [run, "{prompt}"]}
capabilities:
  screenshot: {enabled: true, dir: ~/Pictures/Zora}
  screenRecording: {enabled: true, dir: ~/Movies/Zora, maxMinutes: 30}
context: {enabled: true, transcriptSeconds: 90}
desktopLane: {command: [~/zora-workspace/bin/zora-desk, --fast-only, "{prompt}"], timeoutSeconds: 20}
talk: {enabled: true, harness: pi, idleSeconds: 300, timeoutSeconds: 60}
plugins:
  macos: {config: {sounds: true}}
notifications:
  macos: [captureStarted, commandQueued, jobStarted, jobSucceeded, jobFailed, captureDiscarded, degraded]
  log: ["*"]
```

- `type` is `claude`, `codex`, `pi`, `agy` or `argv`. The first four build their own command line (`claude -p … --output-format
  text`, `codex exec --sandbox workspace-write … -- <prompt>`, `pi -p …`, `agy --output-format text … -p <prompt>`) and put `extraArgs` before the prompt (after
  it for Claude); `executable` overrides the program. `argv` runs `executable` (`claude` when it's left out) with
  `args` exactly as given.
- Codex refuses to run outside a Git repository, so its project folder must be inside one unless its `extraArgs`
  include `--skip-git-repo-check`.
- Settings (and `zorad settings set '{"harness": "codex"}'`) switch `defaultHarness` between `claude`, `codex`, `pi`, `agy` and
  `custom`, adding the entry the first time with the current project folder. An entry you already defined under one
  of those ids is used as it is, so a hand-written `codex` entry keeps its own command line. `customCommand` sets the
  `custom` harness from a command line such as `opencode run {prompt}`: there is no shell, and `{prompt}` goes last
  when the line doesn't place it. `'…'` quotes literally; `"…"` follows the Windows rules, so backslashes stay as
  typed except before a `"` (`"C:\dir\\"` for a trailing one). Its `env` is kept while the program stays the same.
- A running Zora applies the config only when `zorad settings` lists no problems. A save that leaves any is written
  but not in effect, and Settings says so.
- Each agent must be found on `path` or on the login shell's `PATH`, which zorad reads at start with
  `"$SHELL" -ilc` (in a new session, 5 s limit) and again when an agent isn't found. Those folders follow `path`, in
  the job's `PATH` too, so version-manager installs (`~/.nvm/.../bin/pi`) need no setting.
- `permissionMode` is one of `acceptEdits`, `auto`, `dontAsk`, `manual` or `plan`. Without it, Claude Code uses its
  own settings, and anything it would ask about is refused because nobody is there to answer.
- `{prompt}` is always passed as a single argument and never goes through a shell.
- Zora won't start if any harness setting contains a permission-bypass flag (`bypassPermissions`,
  `--dangerously-skip-permissions`, Codex's `--dangerously-bypass-approvals-and-sandbox`, `danger-full-access`,
  `--yolo`, `--ignore-rules`, `--trust`, and `--cd`/`-C`/`--add-dir`/`--worktree`, which move or widen where it may write; Pi's
  `--approve`/`-a`; Antigravity's `--add-dir`). The Codex, Pi and Antigravity flags are also checked when a custom command
  starts `codex`, `pi` or `agy`; any other program gets only the generic checks.
- Jobs on the same workspace run one at a time. The desktop helper and the talk agent each have a slot of their own
  beside them.
- `plugins.macos.config.sounds: false` turns the menu-bar sounds off.
- `voice` is the experimental owner voice check; see [Owner voice](#owner-voice-experimental).
- `capabilities` are tools Zora gives its jobs; see [Capabilities](#capabilities).
- `context` puts what Zora sees in front of each command; see [Context](#context).
- `desktopLane` and `talk` are the desktop lane and the talk agent; see [Active listening](#active-listening).
- `phrases.direct` are commands complete in themselves: said on their own ("Zora, stop recording."), they run at once
  with no "do it". The command text is the phrase without the name. The same rule as for cancel applies: the phrase
  ends what was said, with at most two words before it.

## Capabilities

Zora lends its eyes to the jobs it starts, on macOS and Linux. Each tool is off until its
`capabilities` entry says `enabled: true`. Jobs call them back through `zorad`. Accounts and app tools (Slack, Notion,
mail) belong to the agents: route those commands to an agent that has them (see
[Choosing the agent](#choosing-the-agent)).

| Capability | Command | Needs on macOS | Needs on Linux |
|---|---|---|---|
| `screenshot` | `zorad screenshot` prints the PNG it saved in `dir` | Screen Recording for Zora.app | Hyprland: `grim` on `path`. Elsewhere: a desktop portal |
| `screenRecording` | `zorad record start`, `record stop` (prints the video), `record status` | Screen Recording for Zora.app, `ffmpeg` on `path` | Hyprland: `gpu-screen-recorder` on `path`. Elsewhere: a desktop portal, `gst-launch-1.0` on `path` |

With any capability on, every job gets `ZORA_BIN` (this `zorad`) and `ZORA_TOOLS` (how to use the enabled tools).
The `claude` and `pi` harnesses also get `ZORA_TOOLS` as `--append-system-prompt`; a custom harness passes it on
itself.

- **Screen Recording.** macOS asks once for Zora.app (System Settings → Privacy & Security → Screen & System Audio
  Recording). macOS applies the switch only after Zora.app is quit and reopened; until then every capture asks again,
  and ffmpeg waits at the check instead of failing, so `record start` stops it if no file appears within 6 s.
- **Recording.** `record start` runs the recorder in its own process group, so it outlives the job that started it,
  and stops by itself after `maxMinutes`. Without a `dir`, recordings go to `~/Movies/Zora` as `.mov` on macOS and to
  `~/Videos/Zora` on Linux, without sound: the focused monitor as `.mp4` on Hyprland, the one you picked as `.webm`
  elsewhere. "Zora, stop recording." is
  a `phrases.direct` command.

## Context

With `context.enabled: true`, every command carries what Zora saw as it came in, so the agent starts from it instead
of looking around (each look costs a model round trip, about 2 s):

- the window in front and the others on screen, with their titles (macOS, where titles need Screen Recording, and Linux
  under Hyprland),
- whether a screen recording runs, and the latest screenshot and recording in the capability folders,
- the other jobs still queued or running, with what was asked,
- what the owner said in the last `transcriptSeconds` (default 90): only speech that [voice ID](#owner-voice-experimental)
  scores as the owner's. Other people's, mixed and unscored speech never goes to an agent, so without an enrolled
  voice there is none. During a conversation with the talk agent, a worker command also gets what was said there;
  see [Active listening](#active-listening).

The `claude`, `pi`, `codex` and `agy` harnesses get it in front of the command in the prompt. Every harness also gets it as
`ZORA_CONTEXT`; a custom harness passes it on itself. Zora gathers it in the service loop, in well under 0.1 s on macOS.
`zorad context` prints the screen and capture part of it, which is all the CLI can see.

## Active listening

Zora keeps talking and navigating while workers run. Each piece is a switch; with all of them off Zora works as
before.

```mermaid
flowchart TB
  Det[command heard] --> Ctl{status or stop?}
  Ctl -->|yes| Voice
  Ctl -->|no| Ans{answer me?}
  Ans -->|yes, talk on| Talk["talk agent<br/>no tools, own slot"]
  Ans -->|no| Desk["desktop helper<br/>own slot"]
  Desk -->|exit 3: not mine| Worker[worker queue]
  Talk --> Voice[one voice]
  Worker -->|result| Voice
  Voice -. own voice dropped .-> Det
```

**Desktop lane** (`desktopLane.command`). Every action that doesn't name an agent goes first to a fast helper, in a slot
of its own, so "show me Firefox" never waits behind a worker. `{prompt}` is the command. The helper exits 0 when
it did it (Zora stays quiet: it shows on screen), 3 when the command isn't one of its own and it did nothing (Zora
passes the command on to the agent, once), and anything else when it failed (Zora says why). It gets
`timeoutSeconds` (default 20), and the same `ZORA_BIN`/`ZORA_TOOLS` as a job. A script with a few fixed phrasings
("show me <app>" → `open -a`) that exits 3 for anything else is enough; it must never call a model, and it should
claim only what it positively recognizes ("close Gmail" isn't "show me Gmail"). One action runs at a time and two
can wait; a command past that is rejected, not handed to a worker. The lane doesn't stop a worker from using the
screen too.

**Status, no model.** "Zora, status." (a `phrases.direct` command) or "Hey Zora, how's it going? Answer me." tells
who is on what and for how long (said, and shown as a notification; with speech off only shown): "Claude has been on "review PR 74" for 40 seconds; last step: requested details for
PR 74." For a Pi job (including one a custom harness runs with `--session-id $ZORA_SESSION`) the last step comes from
the tail of its session file in the job's workspace folder, `~/.pi/agent/sessions/--<workspace>--/<time>_<session>.jsonl`,
as a fixed phrase per kind of tool call. Arguments and output are never read out; a step older than the job, an unknown tool or a half-written line
gives state and time only. "Stop Claude" or "stop everything", ended with "do it", stops by name: the jobs
running and the ones waiting, together. "Stop everything" also keeps a command still with the desktop helper from
going on to a worker ("Nothing more goes on to an agent."); a desktop action already under way still finishes. Ended with "answer me" it stops nothing ("answer me" never changes
anything). A bare "Stop it, Zora." ends a conversation that is mid-turn, otherwise stops the one running worker;
with several running Zora names them and asks.

**Talking it through** (`talk`, needs `speakReplies`). "Hey Zora, what should I tell Anna? Answer me." goes to the
talk agent instead of a worker. A `pi` harness runs with no tools, MCP, session, extensions, skills or project files
(`--no-tools --no-mcp --no-session …`), in an empty folder beside the store, and takes only `--model`, `--provider`
and `--thinking` from its `extraArgs`; an `argv` harness runs as configured and
gets `ZORA_TALK=1` and the instructions in `ZORA_TALK_PROMPT`. Each turn is given what Zora sees (as in
[Context](#context), when that's on), the jobs running and their recent results, and the conversation so far.

- One turn at a time. What the person says while a turn runs goes into the next one, in order, and the reply it
  overtook is never said.
- Replies enter the conversation once the person heard them (their playback finished). A turn that failed enters
  as Zora's "Sorry, I couldn't answer that."; a reply that couldn't be played, or was cut off by dictation, enters
  only as a note that Zora answered and the person didn't hear it, never with its text.
- The person hands work over: a worker command given while the conversation is live ("Zora, ask Claude to draft
  that in Slack. Do it.") carries the conversation in its context, with Zora's last answer pinned as what "that"
  means, and the worker is told to ask instead of acting when "that" or a name is unclear. A bare "Zora, do it"
  right after an answer hands over that answer itself ("Do what Zora proposed last."); with no answer heard since
  the person last spoke, Zora asks what to do. While a reply hasn't been heard yet, Zora answers "Wait for my
  answer, then say that again." and starts nothing. Once a worker has it, Zora says "Handed to Claude."
- What a command carries is decided when it is heard: waiting behind the desktop helper doesn't change it. A
  command in the window of a conversation that has ended since does nothing, not even a desktop action ("move
  that left"): Zora answers "That conversation is over. Say the whole request." (a bare "Zora, do it" there is
  just ignored). Status and stop still work there.
- A follow-up in the window of a worker's reply, "Hey Zora" included, still goes to that worker's session, without
  the conversation. To talk instead, let the window close first.
- The conversation ends after `idleSeconds` (default 300) without a turn, or with "Stop it, Zora."
- **A local model** answers in about 0.5 s once loaded (4 s the first time), against about 4 s for tool-free Pi
  (measured on an M-series Mac with Qwen3.5-4B Q4_K_M through Ollama, `think: false`). Point `talk.harness` at an
  `argv` harness whose script posts `ZORA_TALK_PROMPT` and the prompt to Ollama's `/api/chat` and prints the reply,
  for example `local: {type: argv, workspace: ~/zora-workspace, executable: ~/zora-workspace/bin/zora-talk-local,
  args: ["{prompt}"]}` with `talk: {enabled: true, harness: local}`. It is a trial: Pi stays the default.

### One voice

Everything Zora says goes through one queue, one utterance at a time. Answers to the person (talk replies, status,
handoffs) go before worker results. Zora doesn't start while a command is being captured or held back, while
dictation runs or the dictation monitor isn't healthy (it would type Zora's words; dictation starting cuts Zora
off), or less than 0.8 s after the last
speech it heard (at most 5 s, so other people talking can't hold it forever). At most 8 things wait (worker
results are dropped first), nothing is longer than 600 characters, and nothing new starts once Zora shuts down.
Turning `speakReplies` off forgets what is waiting and cuts off what is being said; turning `talk` off does that
for talk replies only and ends the conversation. Losing the dictation monitor's health cuts Zora off too.

The menu bar and notifications show the desktop helper, talk turns and Zora's own answers like jobs, under their
own ids ([protocol.md](protocol.md#notify-core--plugin)). A talk answer is only said, never shown, so a notification can't offer one the person never heard. Speech from an agent or helper itself
(the `zora-desk` worker path speaks when `speakReplies` is off) doesn't go through the one voice and isn't gated. During a conversation a worker's result says whose it is ("Claude
finished: …") and doesn't move the follow-up window away from the conversation.

Speech the microphone picks up while Zora speaks, from 0.25 s before until 1 s after, is Zora's own: it is neither
stored nor matched, however late its segment arrives. Speaking over Zora therefore isn't heard; wait for it to
finish.

## Owner voice (experimental)

On macOS, Linux, and Windows, Zora can tell your voice from other people's. Once you enrol/calibrate, the speech
plugin scores every transcript line against your voiceprint and the transcript shows `[me]`, `[them]` or `[mixed]`
(and color-coded **Me** / **Them** / **Mixed** badges in the Omarchy widget's **Transcript** tab). With
`"voice": {"commands": "owner"}`, only your lines reach the command detector: someone else's "Hey Zora … do it Zora"
does nothing, and their words are left out of a command you're giving. Unscored lines (no voiceprint, too little
speech) count as not yours, so in `owner` mode nothing runs until you enrol; the exception is a line too short to
score while your own command is open, so a quick "Do it, Zora" still runs it. `blockWhilePlaying` (on by default) also
ignores speech heard while media or speakers are playing (built-in/display speakers on macOS; MPRIS2 and active
PipeWire playback on Linux).

Calibrating from the tray or CLI:

- **Omarchy bar widget (`omarchy-zora`)**: open the popup → **Voice** tab → **Calibrate My Voice** (live guided
  recording with mic meter and speech progress bar), **Only My Voice** switch, **Match Threshold** slider,
  **Block While Media Plays** switch, and **Forget**.
- **Linux system tray (`zora-desktop`)**: open **Settings** → **Calibrate My Voice…**, **Only My Voice**,
  **Voice Match Threshold…**, **Block While Media Plays**, or **Forget Voiceprint…**.
- **CLI (Linux / Windows)**:
  ```bash
  zorad voice enroll                    # guided calibration; downloads the ~25 MB WeSpeaker ONNX model on first use
  zorad voice record ~/voice/office.wav # record a test (Enter stops), e.g. you and a colleague taking turns
  zorad voice score ~/voice/office.wav  # each line with its score and me/them/mixed
  zorad voice status                    # model, voiceprint, and current voice settings
  zorad voice forget                    # delete the voiceprint (pass --reset-mode to also switch back to anyone)
  ```
- **CLI (macOS)**:
  ```bash
  Z=~/Applications/Zora.app/Contents/MacOS/zora
  $Z voice enroll                    # about a minute of you talking; downloads the 8 MB model the first time
  $Z voice record ~/voice/office.wav # record a test (Enter stops), e.g. you and a colleague taking turns
  $Z voice score ~/voice/office.wav  # each line with its score and me/them/mixed
  $Z voice status                    # voiceprint, settings, speakers
  $Z voice forget                    # delete the voiceprint
  ```

Enrolling needs only you. It pauses Zora while you read, talk freely and say a few short commands, then sets
`voice.threshold` from your own speech: it scores 0.75 s pieces (about the voiced part of a short command) against a
voiceprint built without them and takes the 10th percentile minus 0.05. The running listener picks up a new or removed
voiceprint within ~2 seconds without a restart. Adjust the threshold any time in **Settings → Voice** (macOS), the
**Voice** tab (Omarchy), or **Settings → Voice Match Threshold…** (Linux tray): lower it if Zora misses you, raise it
if it reacts to other people. `score` shows the numbers behind it, and `enroll --file` takes a recording of only you
instead of the microphone.

How it works: the speech plugin keeps the last minute of 16 kHz mono microphone audio in memory, cuts each final
line's audio to its voiced part, and runs it through a local WeSpeaker speaker-embedding model — CoreML
(`wespeaker_v2.mlmodelc`, CC-BY-4.0) on macOS, or `sherpa-onnx` (`wespeaker_en_voxceleb_resnet34_LM.onnx`, works with
both the local Zipformer and OpenAI-compatible STT backends) on Linux and Windows — in windows of about 3 seconds. The
lowest and highest cosine similarity to your voiceprint go to the core as the segment's `voice`; the core turns them
into `me` / `them` / `mixed` and enforces `voice.commands`. The voiceprint (256 floats, mode `0600`) lives at
`~/.local/share/zora/voice/owner.json` on Linux, `~/Library/Application Support/Zora/voice/owner.json` on macOS, and
`%LOCALAPPDATA%\Zora\voice\owner.json` on Windows (`ZORA_VOICE_DIR` overrides it). Audio is never written to disk
except by `voice record`. It catches people talking near you and audio from speakers; it is not protection against
someone playing a recording of you through another device.

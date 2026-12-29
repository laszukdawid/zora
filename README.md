<p align="center">
  <img src="docs/assets/zora-icon.svg" alt="Zora Sonic Dawn icon" width="96" height="96">
</p>

# Zora

Zora lets you hand a task to your coding agent by voice, in the middle of a conversation, without touching the
keyboard. Say **"Hey Zora"**, say the task, then say **"Do it, Zora"**. Zora passes what you said in between to your
coding agent (Claude Code, Codex, Pi, Antigravity (`agy`), or another you set up), and a notification tells you when
it's done.

> "Hey Zora, add a test for the empty-cart case in the checkout service. Do it, Zora."

Zora runs on Linux (Arch / Omarchy, Ubuntu 24.04+, Fedora), macOS (Apple Silicon, macOS 26+), and Windows
(experimental).

## Why

You're on a call, at a whiteboard, or thinking out loud, and you hit something you want done: a test, a fix, a quick
investigation. Switching to the keyboard breaks the flow, and by the time you've typed it out the thought has moved
on. With Zora you say the task out loud, keep talking, and the agent works in the background. Zora stays silent
unless you turn spoken replies on, so it doesn't interrupt anyone.

Zora also keeps a short running transcript of what it hears, so you can look back at what was just said.

## How it works

```mermaid
sequenceDiagram
    actor You
    participant Zora as Zora (background service)
    participant Agent as Coding agent
    You->>Zora: "Hey Zora"
    Note over Zora: status indicator switches to capturing
    You->>Zora: "add a test for the empty-cart case"
    You->>Zora: "Do it, Zora"
    Zora->>Agent: runs the task in your project folder
    Agent-->>Zora: finishes
    Zora-->>You: notification with the agent's answer
```

Zora listens all the time, but only acts on what you say between "Hey Zora" and "Do it, Zora". Everything else goes
into the local transcript and nowhere else, unless you turn on a feature that shares it (see
[Privacy and safety](#privacy-and-safety)).

A single Rust core (`zorad`) handles command detection, dictation suppression, the transcript store, and running
agents. Native plugins handle microphone capture, speech-to-text, dictation detection, notifications, and the status
indicator on each operating system.

## Install

You need a coding agent (Claude Code, Codex, Pi, Antigravity (`agy`), or another command-line agent) that is already
installed and signed in.

To build and install from source on any supported OS, run `task install` (defined in [Taskfile.yml](Taskfile.yml)), or
follow the platform steps below.

### Linux (Arch / Omarchy, Ubuntu 24.04+, Fedora)

Requires PipeWire and Rust 1.89+ (see [docs/development.md](docs/development.md#linux) for distro build packages).

1. Run `task install` (or `packaging/linux/install.sh`). This builds the binaries into `~/.local/bin`, downloads the
   local `sherpa-onnx` Zipformer speech model, writes a starter config to `~/.config/zora/config.json`, and installs
   the `systemd` user unit.
2. Set your project folder (`harnesses.pi.workspace`) and your dictation app in `dictation.linuxApps` (run
   `zora-dictation watch` while dictating to find its name, or set `"dictation": {"monitor": "none"}` if you don't
   use a dictation tool).
3. Start the service:
   ```bash
   zorad status && systemctl --user enable --now zora
   ```

Linux options:

- **Speech-to-text.** Uses local `sherpa-onnx` Zipformer by default, or any OpenAI-compatible
  `/v1/audio/transcriptions` server (such as Voxtype's local API or `whisper.cpp` server).
- **Spoken replies.** Run `zora-speak setup` to download the local Kokoro int8 neural voice, then set
  `"speakReplies": true` in `~/.config/zora/config.json`.
- **Omarchy bar widget.** Install the companion [omarchy-zora](https://github.com/laszukdawid/omarchy-zora) plugin
  with `omarchy plugin add https://github.com/laszukdawid/omarchy-zora.git --enable` (or copy
  `packaging/linux/omarchy-plugin/laszukdawid.zora` for local development). It renders the animated **Sonic Dawn**
  indicator (the sun sets below the horizon when paused, rises when active, and ripples/sweeps during capture and
  agent runs) with a click popup for the **On/Paused** toggle, **Speak Replies**, **Pause for 1 Hour**, and live
  **Executions** and **Transcript** tabs.

### macOS (Apple Silicon, macOS 26+)

Prebuilt releases ship as `Zora-<version>.dmg` on the
[latest release](https://github.com/laszukdawid/zora/releases/latest), or you can build from source with
`task install` (`packaging/macos/bundle.sh --install`).

The easiest way to install the release on macOS is to ask your coding agent. Paste this, with your own folder and
agent:

```text
Install Zora on this Mac by following
https://github.com/laszukdawid/zora/blob/main/docs/agentic-installation.md
My project folder is ~/code/my-app and my coding agent is Claude Code.
Ask me before any step that needs me.
```

It downloads the app, checks it, runs setup, and connects your agent. It will ask you to allow microphone and
notification access, and to say a test phrase. To do it by hand instead, follow the same
[macOS install guide](docs/agentic-installation.md) yourself.

### Windows (experimental)

Run `task install` (or `powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1`) to build and install
the binaries into `%LOCALAPPDATA%\Zora\bin`, download the local `sherpa-onnx` speech model, write
`%APPDATA%\Zora\config.json`, and register the `\Zora\Zora` logon task.

The Windows plugins have not yet been verified on real hardware, so voice commands stay blocked by default until you
opt in with `"dictation": {"windowsExperimental": true}` (or `"monitor": "none"` if you don't use a dictation tool).
See [docs/development.md](docs/development.md#windows) for details.

## Using Zora

### Give a task

"Hey Zora, *the task*. Do it, Zora." You can also end with "Zora, do it". Pauses while you speak are fine: you have
up to three minutes, with gaps of up to 30 seconds.

### Change your mind

Before you say "Do it", say "Never mind, Zora", "Stop it, Zora" or "Cancel, Zora". Zora drops the task and sends
nothing. (What you said still appears in the transcript.)

### Stop a running task

Say "Stop it, Zora" while the agent is working. Zora stops the most recently started task, and the notification says
so.

### Settings

Open **Settings…** from the tray or menu-bar icon (or run `zorad settings set` from the command line) to change:

- **Names.** Zora also answers to "Nova" out of the box. Add any one-word name of at least three letters that you
  find easy to say ("Jarvis", "Echo"), and "Hey Jarvis … Do it, Jarvis" works.
- **Coding agent.** Claude Code, Codex, Pi, Antigravity (`agy`), or a custom command such as `opencode run {prompt}`.
  Your words go where `{prompt}` is, or at the end.
- **Project folder.** Where the agent works. It can change files there.

Changes apply within a second.

### Pause

Choose **Pause Listening** in the tray or bar menu (or run `zorad pause`). Zora closes its microphone input within a
second, and nothing is heard or saved until you choose **Resume Listening** (or run `zorad resume`). Your system's
active-microphone indicator goes away too, unless another app is recording. A pause stays in force across restarts.
**Pause for 1 Hour** (or `zorad pause 1h`) resumes on its own.

### Read the transcript

Zora keeps about the last 4 hours of what it heard, as text:

```bash
zorad transcript --since 30m
```

(`zorad` is installed at `~/.local/bin/zorad` on Linux, `/Applications/Zora.app/Contents/MacOS/zorad` on macOS, and
`%LOCALAPPDATA%\Zora\bin\zorad.exe` on Windows.)

### Optional features

These are off by default until you turn them on in your config file (`~/.config/zora/config.yaml` or `config.json`, or
`%APPDATA%\Zora\config.json` on Windows):

- **[Spoken replies](docs/development.md#choosing-the-agent).** Zora says the agent's answer out loud (macOS, and
  Linux via `zora-speak`).
- **[Talking it through and the desktop helper](docs/development.md#active-listening).** Ask Zora a question with
  "answer me", or have it open apps while an agent works.
- **[Screenshots and recordings](docs/development.md#capabilities).** Your agent can capture the screen (macOS and
  Linux).
- **[Context](docs/development.md#context).** Each task carries what's on screen and what you just said (macOS and
  Linux).
- **[Owner voice](docs/development.md#owner-voice-experimental)** (macOS, Linux, and Windows). Zora distinguishes
  your voice (`me`) from others (`them`), tags transcripts, and can restrict commands to your voice only. Calibrate
  directly from the Omarchy bar widget's **Voice** tab, the Linux tray **Settings** menu, or `zorad voice enroll`.

## Status indicator

Zora shows its current state in the system tray (Linux and Windows), the Omarchy bar widget, or the macOS menu bar:

| State | Meaning |
|---|---|
| Idle | Listening for "Hey Zora" |
| Capturing | Heard "Hey Zora", waiting for "Do it, Zora" |
| Running | Your agent is working on the task |
| Done | Finished; a notification shows the agent's answer |
| Failed / dropped | The task failed or was dropped |
| Paused | Listening is paused and the microphone is closed |
| Needs setup / attention | A config or plugin problem stopped listening; check the menu or `zorad status` |

The tray and menu bar also list the last few results so you can read an answer after the notification has gone, and
the Omarchy widget adds live **Executions** and **Transcript** tabs. On macOS, short sounds play on wake, task start,
and completion (configurable via `plugins.macos.config.sounds`).

## Privacy and safety

- Speech stays local by default. Audio is never written to disk: Linux and Windows transcribe locally with
  `sherpa-onnx` (unless you point `zora-listen` at a remote OpenAI-compatible transcription server), and macOS uses
  Apple's on-device speech model.
- Zora stores the transcript in a private local database on your machine and removes entries older than 4 hours.
- Zora itself sends nothing over the network unless you configure a remote speech endpoint. It hands your task to
  your coding agent, which works as it does when you use it yourself: it sends the task, and whatever project files it
  reads, to its model provider.
- One optional feature shares more: `context` adds your window titles, other tasks and, with owner voice set up, your
  own recent speech to each task.
- Pausing closes Zora's microphone input. Anything that still reaches Zora while paused is thrown away.
- Your dictation app wins. When a configured push-to-talk dictation app is recording (TypeWhisper by default on macOS,
  or the app configured in `dictation.linuxApps` / `dictation.windowsApps`), nothing you dictate can trigger a task,
  and when Zora can't tell whether you're dictating, it runs nothing.
- Nobody is there to answer the agent's questions while it works, so what it may do depends on the agent:
  - **Claude Code** follows its own permission settings and refuses anything it would normally ask about. To let it
    edit files, set its permission mode to `acceptEdits`.
  - **Codex** can edit the project folder, and its commands run in Codex's sandbox. The folder must be a Git
    repository.
  - **Pi** has no permission prompts or sandbox: whatever it decides to run, it runs.
  - **Antigravity (`agy`)** runs with its configured `extraArgs` (such as `--mode accept-edits`), and uses read-only
    `plan` mode for "answer me" turns.
  - **A custom command** gets exactly the arguments you give it.
- Pick a project folder under version control, and review what the agent did as you would review a colleague's
  change. Zora refuses to start if the agent's settings contain a known permission-bypass flag.

## Troubleshooting

| Problem | What to do |
|---|---|
| Indicator shows needs setup / attention | Open the menu or run `zorad status` to list config and plugin problems. Zora starts listening by itself once they're fixed. |
| Zora isn't running or has no tray / menu-bar icon | On Linux, check `systemctl --user status zora` and `journalctl --user -u zora`. On macOS, check `~/Library/Logs/Zora/zora.log` and run `/Applications/Zora.app/Contents/MacOS/zora install`. On Windows, start the `\Zora\Zora` task or run `zorad run` in a terminal to see logs. |
| Nothing happens when you say "Hey Zora" | Make sure Zora isn't paused, then run `zorad status` (and on macOS `zora status`) to check microphone access and the speech model. On Linux, check your PipeWire input and `dictation.linuxApps` (or set `"dictation": {"monitor": "none"}` if you don't use a dictation app). |
| "Hey Zora" is heard, but the task never runs | A dictation app may have been listening at the same time (or the dictation monitor may be unhealthy), or the task took longer than three minutes. The notification says why it was dropped. |
| A task fails with "not found on PATH" | Zora looks where a new login shell looks. Check that `command -v <agent>` finds it in a new terminal; if it only works elsewhere, add its folder to `path` in your config file ([docs/development.md](docs/development.md#configuration)). |
| Your name is often misheard | Add a second, more distinct name in **Settings…** or with `zorad names add <name>`. Zora already accepts common mishearings ("Zara", "Sora" for "Zora"). |

## Etymology

Zora (also *Zorya* or *Zorza*) is a dawn deity from Slavic mythology. In Slavic folklore, Zora governs the dawn and
twilight and often appears as the Morning and Evening Stars. The word itself means "dawn" or "aurora" across Slavic
languages, which is where both the project's name and its Sonic Dawn icon come from.

## For developers

Building from source, the tests, the full configuration reference, and the plugin protocol are in
[docs/development.md](docs/development.md), [docs/design.md](docs/design.md) and
[docs/protocol.md](docs/protocol.md).

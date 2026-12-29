import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

BarWidget {
  id: root
  moduleName: "laszukdawid.zora"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // Live state from zora-desktop's status.json; can also be overridden via
  // `omarchy agent look plugin --set previewState=listening` for visual inspection.
  property string zoraState: "stopped"
  property string previewState: ""
  readonly property bool isPreview: previewState !== ""
  readonly property string activeState: isPreview ? previewState : zoraState
  property bool zoraRunning: false
  property bool zoraPaused: false
  property string stateLine: ""
  property string statusTooltip: ""
  property bool pauseEnabled: false
  property bool showPauseHour: false
  property bool speakReplies: false
  property bool speechAvailable: true
  property bool speechKnown: false
  property bool speakPending: false
  property bool voiceKnown: false
  property string voiceCommands: "anyone"
  readonly property bool voiceOwnerOnly: voiceCommands === "owner"
  property real voiceThreshold: 0.5
  property bool voiceBlockWhilePlaying: true
  property bool voiceEnrolled: false
  property real voiceEnrolledSeconds: 0
  property bool voicePending: false
  property real queuedVoiceThreshold: -1
  property bool confirmForget: false
  property bool calibrating: false
  property string calibrationPhase: ""
  property real calibrationElapsed: 0
  property real calibrationMaxSeconds: 45
  property real calibrationSpeechSeconds: 0
  property real calibrationTargetSeconds: 25
  property real calibrationLevel: 0
  property bool calibrationCanFinish: false
  property bool calibrationCancelling: false
  property bool calibrationStarted: false
  property string calibrationErr: ""
  property string calibrationStdoutBuf: ""
  property int calibrationStdoutChars: 0
  property bool calibrationOverflowed: false
  property bool hasCalibrationResult: false
  property real calibrationResultThreshold: 0.5
  property real calibrationResultMin: 0
  property real calibrationResultMax: 0
  property string activeStep: ""
  property var recentResponses: []
  property var recentTranscript: []
  property var stoppingJobs: ({})
  property var pendingCancels: []
  property string activeCancelId: ""
  property bool supportsTrace: false
  property bool supportsQueuedCancel: false
  property bool supportsVoice: false
  readonly property bool traceAvailable: isPreview || supportsTrace
  readonly property bool queuedCancelAvailable: isPreview || supportsQueuedCancel
  readonly property bool voiceAvailable: isPreview || supportsVoice || voiceKnown
  property string activeTab: "responses"
  property string lastError: ""
  property bool popupOpen: false
  readonly property bool opened: popupOpen

  readonly property string homeDir: Quickshell.env("HOME") || ""
  readonly property string stateDir: Quickshell.env("XDG_STATE_HOME") || (homeDir + "/.local/state")
  property string shellCwd: ""
  readonly property string configuredStatusPath: String(root.setting("statusFile", "") || "").trim()
  readonly property string statusPath: configuredStatusPath !== "" ? configuredStatusPath : (stateDir + "/zora/status.json")
  readonly property string configuredZoradBin: String(root.setting("zorad", "") || "").trim()
  property string resolvedZoradBin: ""
  property string resolvedForConfig: ""
  property int resolveSeq: 0
  property int activeResolveSeq: 0
  property string activeResolveTarget: ""
  property bool resolveRerunNeeded: false
  property int probeSeq: 0
  property int activeProbeSeq: 0
  property string activeProbeBin: ""
  property bool probeRerunNeeded: false
  property int binGeneration: 0
  property int commandsGen: 0
  property int transcriptGen: 0
  property bool statusReadQueued: false
  property bool statusReadPreserveError: false
  property bool statusReadQueuedPreserveError: false
  property bool statusMissingOrFailed: true

  readonly property int statusReadTimeoutMs: 3000
  readonly property int resolveTimeoutMs: 5000
  readonly property int probeTimeoutMs: 5000
  readonly property int historyTimeoutMs: 10000
  readonly property int actionTimeoutMs: 10000
  readonly property bool hasStoppingJobs: Object.keys(stoppingJobs).length > 0
  readonly property string zoradBin: (resolvedZoradBin !== "" && resolvedForConfig === configuredZoradBin)
    ? resolvedZoradBin
    : (configuredZoradBin !== ""
      ? Model.resolveLocalPath(configuredZoradBin, root.homeDir, root.shellCwd, false)
      : (homeDir + "/.local/bin/zorad"))
  readonly property string zoradConfig: String(root.setting("zoradConfig", "") || "").trim()
  readonly property string resolvedZoradConfig: Model.resolveLocalPath(zoradConfig, root.homeDir, root.shellCwd, true)

  readonly property bool isPaused: isPreview ? previewState === "paused" : zoraPaused
  readonly property bool isUrgent: activeState === "failed" || activeState === "degraded"
  readonly property bool reducedMotion: Style.reduceMotion || root.underFullscreen

  function open() {
    popupOpen = true
  }

  function close() {
    popupOpen = false
  }

  function toggle() {
    popupOpen = !popupOpen
  }

  Component.onCompleted: {
    syncExecutionsModel(root.recentResponses)
    resolveZorad()
    if (!root.isPreview) readStatusFile()
  }
  onStatusPathChanged: {
    if (root.isPreview) return
    root.statusMissingOrFailed = true
    if (statusReadProc.running) {
      root.statusReadQueued = true
      statusReadProc.abort("cancelled")
    } else {
      readStatusFile()
    }
  }
  onConfiguredZoradBinChanged: {
    root.binGeneration++
    root.resolveSeq++
    root.resolvedZoradBin = ""
    root.resolvedForConfig = ""
    root.probeSeq++
    root.supportsTrace = false
    root.supportsQueuedCancel = false
    root.supportsVoice = false
    resolveZorad()
  }
  onRecentResponsesChanged: syncExecutionsModel(root.recentResponses)

  onPopupOpenChanged: {
    if (!popupOpen) root.confirmForget = false
    if (popupOpen && !isPreview) refreshHistory()
  }

  Component.onDestruction: {
    enrollDeadlineTimer.stop()
    enrollKillTimer.stop()
    if (enrollProc.running) enrollProc.signal(15)
  }

  function resolveZorad() {
    if (resolveProc.running) {
      root.resolveRerunNeeded = true
      return
    }
    root.resolveSeq++
    root.activeResolveSeq = root.resolveSeq
    root.activeResolveTarget = root.configuredZoradBin
    root.resolveRerunNeeded = false
    // Preserve symlink traversal: keep absolute paths verbatim (no lexical `..` collapsing
    // across symlinks) and prepend `pwd -P` only for relative paths containing `/`.
    resolveProc.start([
      "bash", "-c",
      'cwd=$(pwd -P); printf "%s\\n" "$cwd"; ' +
      'if [ -n "$1" ]; then ' +
        'p="$1"; ' +
        'case "$p" in "~") p="$HOME";; "~/"*) p="$HOME/${p#\\~/}";; esac; ' +
        'case "$p" in ' +
          '/*) printf "%s\\n" "$p" ;; ' +
          '*/*) printf "%s/%s\\n" "$cwd" "${p#./}" ;; ' +
          '*) command -v "$p" 2>/dev/null || printf "%s\\n" "$p" ;; ' +
        'esac; ' +
        'exit 0; ' +
      'fi; ' +
      'for c in "$HOME/.local/bin/zorad" "$(command -v zorad 2>/dev/null)"; do ' +
        '[ -n "$c" ] && [ -x "$c" ] && { printf "%s\\n" "$c"; exit 0; }; ' +
      'done',
      "resolve-zorad",
      root.activeResolveTarget
    ], root.resolveTimeoutMs)
  }

  function probeCapabilities() {
    if (isPreview || root.zoradBin === "") return
    if (probeProc.running) {
      root.probeRerunNeeded = true
      return
    }
    root.probeRerunNeeded = false
    root.probeSeq++
    root.activeProbeSeq = root.probeSeq
    root.activeProbeBin = root.zoradBin
    probeProc.start([root.activeProbeBin, "--help"], root.probeTimeoutMs)
  }

  function formatTime(unixSeconds) {
    var s = Number(unixSeconds)
    if (!isFinite(s) || s <= 0) return ""
    var d = new Date(s * 1000)
    return d.toLocaleTimeString(Qt.locale(Commons.I18n.formatLocale), "HH:mm")
  }

  function zoradCmd(args) {
    return Model.buildZoradCommand(root.zoradBin, root.resolvedZoradConfig, args)
  }

  function readStatusFile(preserveError) {
    if (root.isPreview) return
    var keepErr = preserveError === true
    var cmd = Model.buildStatusReadCommand(root.statusPath)
    if (cmd.length === 0) {
      root.handleStatusLoadFailed("")
      return
    }
    if (statusReadProc.running) {
      if (keepErr || root.statusReadPreserveError) {
        root.statusReadPreserveError = true
        root.statusReadQueuedPreserveError = true
      }
      root.statusReadQueued = true
      return
    }
    root.statusReadPreserveError = keepErr
    statusReadProc.start(cmd, root.statusReadTimeoutMs)
  }

  function handleStatusLoadFailed(errorMessage) {
    root.statusMissingOrFailed = true
    root.zoraRunning = false
    root.zoraPaused = false
    root.zoraState = "stopped"
    root.pauseEnabled = false
    root.showPauseHour = false
    root.speechKnown = false
    root.voiceKnown = false
    root.activeStep = ""
    root.stateLine = ""
    root.statusTooltip = ""
    if (errorMessage && errorMessage !== "") {
      root.lastError = errorMessage
    }
    if (!retryTimer.running) retryTimer.start()
  }

  function applyStatus(raw, preserveError) {
    var parsed = Model.parseStatus(raw)
    if (!parsed.ok) return
    var recovered = root.statusMissingOrFailed
    root.statusMissingOrFailed = false
    root.zoraState = parsed.icon
    root.zoraRunning = parsed.running
    root.zoraPaused = parsed.paused
    root.stateLine = parsed.stateLine
    root.statusTooltip = parsed.tooltip
    root.pauseEnabled = parsed.pauseEnabled
    root.showPauseHour = parsed.showPauseHour
    if (parsed.speechKnown) {
      root.speakReplies = parsed.speakReplies
      root.speechKnown = true
      root.speakPending = false
    } else {
      root.speechKnown = false
    }
    root.speechAvailable = parsed.speechAvailable
    if (parsed.voiceKnown) {
      root.voiceKnown = true
      var voiceSaveBusy = voiceSettingsProc.running || voiceForgetProc.running || root.queuedVoiceThreshold >= 0
      if (!voiceSaveBusy) {
        root.voiceCommands = parsed.voiceCommands
        root.voiceThreshold = parsed.voiceThreshold
        root.voiceBlockWhilePlaying = parsed.voiceBlockWhilePlaying
        root.voicePending = false
        voicePendingFallbackTimer.stop()
      }
      if (!voiceForgetProc.running) {
        root.voiceEnrolled = parsed.voiceEnrolled
        root.voiceEnrolledSeconds = parsed.voiceEnrolledSeconds
      }
    } else {
      root.voiceKnown = false
    }
    root.activeStep = parsed.activeStep
    if (!preserveError) root.lastError = ""
    retryTimer.stop()
    if (recovered) {
      // Re-arm watcher if the status directory was created after startup.
      statusFile.watchChanges = false
      statusFile.watchChanges = true
    }
  }

  ListModel {
    id: executionsModel
  }

  function executionRowObject(item) {
    return {
      execId: String(item.id || ""),
      time: String(item.time || ""),
      harness: String(item.harness || ""),
      prompt: String(item.prompt || ""),
      status: String(item.status || ""),
      summary: String(item.summary || ""),
      sessionId: String(item.sessionId || ""),
      workspace: String(item.workspace || "")
    }
  }

  // Update ListModel in place by stable execution id so 2s refreshes never recreate
  // unchanged row delegates or drop in-flight Trace/Stop clicks.
  function syncExecutionsModel(items) {
    var list = (items && typeof items.length === "number") ? items : []
    var fields = ["execId", "time", "harness", "prompt", "status", "summary", "sessionId", "workspace"]
    for (var i = 0; i < list.length; i++) {
      var target = executionRowObject(list[i])
      var found = -1
      if (target.execId !== "") {
        for (var j = i; j < executionsModel.count; j++) {
          if (executionsModel.get(j).execId === target.execId) {
            found = j
            break
          }
        }
      } else if (i < executionsModel.count && executionsModel.get(i).execId === "") {
        found = i
      }
      if (found === -1) {
        executionsModel.insert(i, target)
      } else {
        if (found !== i) executionsModel.move(found, i, 1)
        var cur = executionsModel.get(i)
        for (var k = 0; k < fields.length; k++) {
          var key = fields[k]
          if (cur[key] !== target[key]) {
            executionsModel.setProperty(i, key, target[key])
          }
        }
      }
    }
    while (executionsModel.count > list.length) {
      executionsModel.remove(executionsModel.count - 1)
    }
  }

  function applyCommands(raw) {
    var parsed = Model.parseCommands(raw, formatTime)
    if (!parsed.ok) return
    if (parsed.capabilities && parsed.capabilities.known) {
      root.supportsTrace = parsed.capabilities.trace
      root.supportsQueuedCancel = parsed.capabilities.queuedCancel
    }
    root.recentResponses = parsed.items
    // Reconcile against all active jobs in the full commands payload (not just the 10 visible rows),
    // keeping in-flight and queued CLI cancel requests tracked until zorad reports them terminal.
    var reconciled = Model.reconcileStoppingJobs(
      root.stoppingJobs,
      parsed.activeIds,
      root.activeCancelId,
      root.pendingCancels
    )
    if (reconciled.changed) root.stoppingJobs = reconciled.next
  }

  function applyTranscript(raw) {
    var parsed = Model.parseTranscript(raw, formatTime)
    if (parsed.ok) root.recentTranscript = parsed.items
  }

  function refreshCommands() {
    if (!commandsProc.running) {
      root.commandsGen = root.binGeneration
      commandsProc.start(zoradCmd(["commands", "--since", "24h", "--json"]), root.historyTimeoutMs)
    }
  }

  function refreshHistory() {
    refreshCommands()
    if (root.popupOpen && !transcriptProc.running) {
      root.transcriptGen = root.binGeneration
      transcriptProc.start(zoradCmd(["transcript", "--since", "1h", "--last", "15", "--json"]), root.historyTimeoutMs)
    }
  }

  function runZorad(args) {
    if (cmdProc.running) return false
    root.lastError = ""
    return cmdProc.start(zoradCmd(args), root.actionTimeoutMs)
  }

  function pauseListening() {
    if (!root.zoraRunning || !root.pauseEnabled) return false
    return runZorad(["pause"])
  }

  function resumeListening() {
    if (!root.zoraRunning || !root.pauseEnabled) return false
    return runZorad(["resume"])
  }

  function togglePause() {
    if (!root.zoraRunning || !root.pauseEnabled) return false
    return runZorad(root.isPaused ? ["resume"] : ["pause"])
  }

  function pauseOneHour() {
    if (!root.zoraRunning || !root.pauseEnabled) return false
    return runZorad(["pause", "1h"])
  }

  function toggleSpeak() {
    if (!root.zoraRunning || !root.speechAvailable || root.speakPending || speakProc.running) return false
    root.lastError = ""
    root.speakPending = true
    var next = !root.speakReplies
    return speakProc.start(
      zoradCmd(["settings", "set", JSON.stringify({ speakReplies: next })]),
      root.actionTimeoutMs
    )
  }

  function applyVoiceSetting(voicePatch) {
    if (!root.zoraRunning || voiceSettingsProc.running || voiceForgetProc.running) return false
    var cmd = Model.buildVoiceSettingsCommand(root.zoradBin, root.resolvedZoradConfig, voicePatch)
    if (cmd.length === 0) return false
    root.lastError = ""
    root.voicePending = true
    voicePendingFallbackTimer.restart()
    if (!voiceSettingsProc.start(cmd, root.actionTimeoutMs)) {
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      return false
    }
    return true
  }

  function toggleOwnerOnly() {
    if (!root.voiceEnrolled && !root.voiceOwnerOnly) return false
    var next = root.voiceOwnerOnly ? "anyone" : "owner"
    if (root.isPreview) {
      root.voiceCommands = next
      return true
    }
    if (!applyVoiceSetting({ commands: next })) return false
    root.voiceCommands = next
    return true
  }

  function setVoiceThreshold(value) {
    var v = Math.round(Math.max(0.10, Math.min(0.80, Number(value))) * 100) / 100
    if (!isFinite(v)) return false
    if (root.isPreview) {
      root.voiceThreshold = v
      return true
    }
    if (!root.zoraRunning) return false
    root.voiceThreshold = v
    if (voiceSettingsProc.running || voiceForgetProc.running) {
      // Queue the latest threshold (e.g. rapid mouse-wheel ticks on PanelSlider) so the
      // displayed value is always persisted once the in-flight voice command finishes.
      root.queuedVoiceThreshold = v
      return true
    }
    root.queuedVoiceThreshold = -1
    if (!applyVoiceSetting({ threshold: v })) {
      root.readStatusFile(true)
      return false
    }
    return true
  }

  function flushQueuedVoiceThreshold() {
    if (root.queuedVoiceThreshold < 0) return false
    var next = root.queuedVoiceThreshold
    root.queuedVoiceThreshold = -1
    if (!root.zoraRunning || voiceSettingsProc.running || voiceForgetProc.running) {
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      if (!root.isPreview) root.readStatusFile(true)
      return false
    }
    if (!applyVoiceSetting({ threshold: next })) {
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      if (!root.isPreview) root.readStatusFile(true)
      return false
    }
    return true
  }

  function toggleBlockWhilePlaying() {
    var next = !root.voiceBlockWhilePlaying
    if (root.isPreview) {
      root.voiceBlockWhilePlaying = next
      return true
    }
    if (!applyVoiceSetting({ blockWhilePlaying: next })) return false
    root.voiceBlockWhilePlaying = next
    return true
  }

  function startCalibration() {
    if (root.calibrating || enrollProc.running || voiceSettingsProc.running || voiceForgetProc.running || !root.voiceAvailable) return false
    var cmd = Model.buildVoiceEnrollCommand(root.zoradBin, root.resolvedZoradConfig, !root.voiceEnrolled || root.voiceOwnerOnly)
    if (cmd.length === 0) return false
    root.lastError = ""
    root.confirmForget = false
    root.hasCalibrationResult = false
    root.calibrationErr = ""
    root.calibrationStdoutBuf = ""
    root.calibrationStdoutChars = 0
    root.calibrationOverflowed = false
    root.calibrationCancelling = false
    root.calibrationStarted = false
    root.calibrationPhase = "downloading"
    root.calibrationElapsed = 0
    root.calibrationMaxSeconds = 45
    root.calibrationSpeechSeconds = 0
    root.calibrationTargetSeconds = 25
    root.calibrationLevel = 0
    root.calibrationCanFinish = false
    root.calibrating = true
    root.activeTab = "voice"
    if (root.isPreview) {
      root.calibrationPhase = "recording"
      return true
    }
    enrollDeadlineTimer.restart()
    enrollProc.command = cmd
    enrollProc.running = true
    return true
  }

  function finishCalibration() {
    if (!root.calibrating || !root.calibrationCanFinish || !enrollProc.running) return false
    enrollProc.write("finish\n")
    return true
  }

  function cancelCalibration() {
    if (!root.calibrating) return false
    if (root.isPreview) {
      root.calibrating = false
      root.calibrationPhase = ""
      return true
    }
    if (root.calibrationCancelling) return true
    root.calibrationCancelling = true
    if (enrollProc.running) {
      enrollProc.write("cancel\n")
      enrollProc.signal(15)
      enrollKillTimer.restart()
    } else {
      root.calibrating = false
      root.calibrationCancelling = false
      root.calibrationPhase = ""
      enrollDeadlineTimer.stop()
    }
    return true
  }

  function forgetVoice() {
    if (!root.voiceEnrolled || root.calibrating || enrollProc.running || voiceSettingsProc.running || voiceForgetProc.running) return false
    root.confirmForget = false
    confirmForgetTimer.stop()
    if (root.isPreview) {
      root.voiceEnrolled = false
      root.voiceEnrolledSeconds = 0
      root.voiceCommands = "anyone"
      root.hasCalibrationResult = false
      return true
    }
    var cmd = Model.buildVoiceForgetCommand(root.zoradBin, root.resolvedZoradConfig)
    if (cmd.length === 0) return false
    root.lastError = ""
    root.queuedVoiceThreshold = -1
    root.hasCalibrationResult = false
    root.voicePending = true
    voicePendingFallbackTimer.restart()
    if (!voiceForgetProc.start(cmd, root.actionTimeoutMs)) {
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      return false
    }
    return true
  }

  function speakerLabel(speaker) {
    if (speaker === "me") return strings.t("speaker.me")
    if (speaker === "them") return strings.t("speaker.them")
    if (speaker === "mixed") return strings.t("speaker.mixed")
    return ""
  }

  function speakerColor(speaker) {
    if (speaker === "me") return "#38d9a9"
    if (speaker === "them") return "#e5c07b"
    return Commons.Color.muted
  }

  function restartService() {
    if (restartProc.running) return false
    root.lastError = ""
    return restartProc.start(
      ["systemctl", "--user", "--no-block", "restart", "zora.service"],
      root.actionTimeoutMs
    )
  }

  function setJobStopping(jobId, stopping) {
    var next = Object.assign({}, root.stoppingJobs)
    if (stopping) {
      next[jobId] = Date.now()
    } else {
      delete next[jobId]
    }
    root.stoppingJobs = next
  }

  function expireUnconfirmedStops() {
    var now = Date.now()
    var expired = false
    var next = {}
    for (var key in root.stoppingJobs) {
      var ts = Number(root.stoppingJobs[key])
      if (key === root.activeCancelId || root.pendingCancels.indexOf(key) >= 0) {
        next[key] = ts
      } else if (isFinite(ts) && (now - ts) < 15000) {
        next[key] = ts
      } else {
        expired = true
      }
    }
    if (expired) {
      root.stoppingJobs = next
      root.lastError = strings.t("error.cancelUnconfirmed")
      if (root.popupOpen && !root.isPreview) root.refreshHistory()
    }
  }

  function pumpCancelQueue() {
    if (cancelProc.running || root.pendingCancels.length === 0) return
    var nextId = root.pendingCancels[0]
    root.pendingCancels = root.pendingCancels.slice(1)
    var cmd = Model.buildCancelJobCommand(root.zoradBin, root.resolvedZoradConfig, nextId)
    if (cmd.length === 0) {
      setJobStopping(nextId, false)
      pumpCancelQueue()
      return
    }
    root.activeCancelId = nextId
    cancelProc.start(cmd, root.actionTimeoutMs)
  }

  function enqueueCancel(id) {
    if (root.stoppingJobs[id]) return true
    root.lastError = ""
    setJobStopping(id, true)
    root.pendingCancels = root.pendingCancels.concat([id])
    pumpCancelQueue()
    return true
  }

  // IPC callers pass a full canonical job ID; let authoritative `zorad jobs cancel` decide
  // whether the job is currently cancellable instead of rejecting based on stale popup cache.
  function cancelJobById(jobId) {
    var checked = Model.validateIpcJobId(jobId)
    if (!checked.ok) return checked.reason
    enqueueCancel(checked.id)
    return "ok"
  }

  function cancelJob(item) {
    if (!Model.canStopExecution(item, root.queuedCancelAvailable)) return false
    return enqueueCancel(item.id)
  }

  function openTraceById(jobId) {
    if (!root.traceAvailable) return "unsupported"
    var checked = Model.validateIpcJobId(jobId)
    if (!checked.ok) return checked.reason
    var cmd = Model.buildTraceLaunchCommand(
      root.zoradBin,
      root.resolvedZoradConfig,
      checked.id,
      root.homeDir,
      root.shellCwd
    )
    if (cmd.length === 0) return "invalid"
    root.lastError = ""
    root.popupOpen = false
    Commons.Util.execArgv(cmd)
    return "ok"
  }

  function openTrace(item) {
    if (!Model.canInspectExecution(item, root.traceAvailable)) return false
    var cmd = Model.buildTraceLaunchCommand(
      root.zoradBin,
      root.resolvedZoradConfig,
      item.id,
      root.homeDir,
      root.shellCwd
    )
    if (cmd.length === 0) return false
    root.lastError = ""
    root.popupOpen = false
    Commons.Util.execArgv(cmd)
    return true
  }

  function executionStatusLabel(item) {
    if (Model.isCancelledExecution(item)) return strings.t("exec.stopped")
    var s = item ? item.status : ""
    if (s === "succeeded") return strings.t("exec.done")
    if (s === "running") return strings.t("exec.running")
    if (s === "starting") return strings.t("exec.starting")
    if (s === "queued") return strings.t("exec.queued")
    if (s === "failed") return strings.t("exec.failed")
    if (s === "interrupted") return strings.t("exec.interrupted")
    if (s === "expired") return strings.t("exec.expired")
    if (s === "ambiguous") return strings.t("exec.ambiguous")
    return s
  }

  Commons.Translations {
    id: strings
    directory: Qt.resolvedUrl("i18n")
  }

  ShellIpc {
    target: "laszukdawid.zora"

    function open(): void { root.open() }
    function close(): void { root.close() }
    function show(): void { root.open() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggle() }
    function pause(): string { return root.pauseListening() ? "ok" : "unavailable" }
    function resume(): string { return root.resumeListening() ? "ok" : "unavailable" }
    function togglePause(): string { return root.togglePause() ? "ok" : "unavailable" }
    function pauseHour(): string { return root.pauseOneHour() ? "ok" : "unavailable" }
    function toggleSpeak(): string { return root.toggleSpeak() ? "ok" : "unavailable" }
    function toggleOwnerOnly(): string { return root.toggleOwnerOnly() ? "ok" : "unavailable" }
    function setVoiceThreshold(threshold: real): string { return root.setVoiceThreshold(threshold) ? "ok" : "invalid" }
    function calibrateVoice(): string {
      root.activeTab = "voice"
      root.open()
      return root.startCalibration() ? "ok" : "unavailable"
    }
    function cancelCalibration(): string { return root.cancelCalibration() ? "ok" : "idle" }
    function forgetVoice(): string { return root.forgetVoice() ? "ok" : "unavailable" }
    function restart(): string { return root.restartService() ? "ok" : "unavailable" }
    function cancel(jobId: string): string { return root.cancelJobById(jobId) }
    function trace(jobId: string): string { return root.openTraceById(jobId) }
    function status(): string {
      return JSON.stringify({
        state: root.activeState,
        running: root.zoraRunning,
        paused: root.isPaused,
        speakReplies: root.speakReplies,
        speechAvailable: root.speechAvailable,
        voiceEnrolled: root.voiceEnrolled,
        voiceOwnerOnly: root.voiceOwnerOnly,
        voiceThreshold: root.voiceThreshold,
        voiceBlockWhilePlaying: root.voiceBlockWhilePlaying,
        calibrating: root.calibrating,
        activeStep: root.activeStep,
        stateLine: root.stateLine
      })
    }
  }

  // Live refresh while the popup is open, or briefly (commands-only) while confirming Stop requests.
  Timer {
    id: liveHistoryTimer
    interval: 2000
    repeat: true
    running: (root.popupOpen || root.hasStoppingJobs) && !root.isPreview
    onTriggered: root.popupOpen ? root.refreshHistory() : root.refreshCommands()
  }

  // Quick follow-up refresh after stopping a job so the status flips promptly (even if popup closed).
  Timer {
    id: quickRefreshTimer
    interval: 400
    repeat: false
    onTriggered: {
      if (!root.isPreview && (root.popupOpen || root.hasStoppingJobs)) {
        root.popupOpen ? root.refreshHistory() : root.refreshCommands()
      }
    }
  }

  // Expire unconfirmed Stop requests (e.g. if the daemon is down and never consumes a queued marker).
  Timer {
    id: stopConfirmTimer
    interval: 2000
    repeat: true
    running: !root.isPreview && root.hasStoppingJobs
    onTriggered: root.expireUnconfirmedStops()
  }

  // Coalesce bursty file notifications before reading status.json.
  Timer {
    id: statusDebounce
    interval: 50
    repeat: false
    onTriggered: root.readStatusFile()
  }

  // Bounded retry if the status file or its parent directory didn't exist at startup.
  Timer {
    id: retryTimer
    interval: 10000
    repeat: true
    onTriggered: if (!root.isPreview) root.readStatusFile()
  }

  // Clear pending state if status.json already matched the saved value or didn't rewrite.
  Timer {
    id: voicePendingFallbackTimer
    interval: 2500
    repeat: false
    onTriggered: {
      if (root.voicePending && !voiceSettingsProc.running && !voiceForgetProc.running && root.queuedVoiceThreshold < 0) {
        root.voicePending = false
        if (!root.isPreview) root.readStatusFile(true)
      }
    }
  }

  // Auto-disarm the two-step Forget Voiceprint confirmation after 4 s.
  Timer {
    id: confirmForgetTimer
    interval: 4000
    repeat: false
    onTriggered: root.confirmForget = false
  }

  // Generous wall-clock cap for model download + calibration recording.
  Timer {
    id: enrollDeadlineTimer
    interval: 240000
    repeat: false
    onTriggered: {
      if (root.calibrating) {
        root.lastError = strings.t("error.voiceCalibrationTimeout")
        root.cancelCalibration()
      }
    }
  }

  // SIGKILL escalation if SIGTERM cancel didn't finish within 3 s.
  Timer {
    id: enrollKillTimer
    interval: 3000
    repeat: false
    onTriggered: {
      if (enrollProc.running) enrollProc.signal(9)
    }
  }

  // Watch status.json for change notifications without preloading or buffering the full file.
  FileView {
    id: statusFile
    path: root.statusPath
    watchChanges: true
    preload: false
    printErrors: false
    onFileChanged: if (!root.isPreview) statusDebounce.restart()
  }

  BoundedProcess {
    id: statusReadProc
    maxStdoutChars: Model.MAX_STATUS_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.statusReadTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      var queued = root.statusReadQueued
      var preserveErr = root.statusReadPreserveError
      var queuedPreserveErr = root.statusReadQueuedPreserveError
      root.statusReadQueued = false
      root.statusReadPreserveError = false
      root.statusReadQueuedPreserveError = false
      if (ok) {
        root.applyStatus(out, preserveErr)
      } else if (failureReason === "tooLarge") {
        root.handleStatusLoadFailed(strings.t("error.statusTooLarge"))
      } else if (failureReason === "timeout") {
        root.handleStatusLoadFailed(strings.t("error.statusTimeout"))
      } else if (failureReason === "startFailed") {
        root.handleStatusLoadFailed(strings.t("error.statusReadFailed"))
      } else if (failureReason === "") {
        root.handleStatusLoadFailed("")
      }
      if (queued && (ok || failureReason === "cancelled")) {
        root.readStatusFile(queuedPreserveErr)
      }
    }
  }

  BoundedProcess {
    id: resolveProc
    maxStdoutChars: Model.MAX_RESOLVE_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.resolveTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) {
        var lines = String(out || "").trim().split("\n")
        if (lines.length > 0 && lines[0].trim().length > 0) {
          root.shellCwd = lines[0].trim()
        }
        var stale = root.activeResolveSeq !== root.resolveSeq || root.activeResolveTarget !== root.configuredZoradBin
        if (!stale && lines.length > 1 && lines[1].trim().length > 0) {
          var nextBin = lines[1].trim()
          if (root.resolvedZoradBin !== nextBin) root.binGeneration++
          root.resolvedZoradBin = nextBin
          root.resolvedForConfig = root.activeResolveTarget
        }
        if (!stale) root.probeCapabilities()
      }
      if (root.resolveRerunNeeded || root.activeResolveTarget !== root.configuredZoradBin) {
        root.resolveZorad()
      }
    }
  }

  BoundedProcess {
    id: probeProc
    maxStdoutChars: Model.MAX_HELP_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.probeTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (failureReason === "" && out !== "" &&
          root.activeProbeSeq === root.probeSeq && root.activeProbeBin === root.zoradBin) {
        var caps = Model.parseZoradHelpCapabilities(out)
        if (caps.known) {
          root.supportsTrace = caps.trace
          root.supportsQueuedCancel = caps.queuedCancel
          root.supportsVoice = caps.voice
        }
      }
      if (!root.isPreview && root.zoradBin !== "" &&
          (root.probeRerunNeeded || root.activeProbeSeq !== root.probeSeq || root.activeProbeBin !== root.zoradBin)) {
        root.probeCapabilities()
      }
    }
  }

  BoundedProcess {
    id: cmdProc
    maxStdoutChars: 1024
    maxStderrChars: Model.MAX_STDERR_CHARS
    abortOnStdoutOverflow: false
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) return
      if (failureReason === "timeout") {
        root.lastError = strings.t("error.commandTimeout")
      } else if (failureReason === "startFailed") {
        root.lastError = strings.t("error.commandStart")
      } else {
        root.lastError = strings.t("error.command").arg(exitCode)
      }
    }
  }

  BoundedProcess {
    id: speakProc
    maxStdoutChars: Model.MAX_SETTINGS_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) {
        var problems = Model.parseSettingsProblems(out)
        if (problems.length > 0) {
          root.speakPending = false
          root.lastError = strings.t("error.notApplied").arg(problems.join("; "))
        }
        return
      }
      root.speakPending = false
      if (failureReason === "timeout") {
        root.lastError = strings.t("error.commandTimeout")
      } else if (failureReason === "tooLarge") {
        root.lastError = strings.t("error.commandTooLarge")
      } else if (failureReason === "startFailed") {
        root.lastError = strings.t("error.commandStart")
      } else {
        root.lastError = strings.t("error.command").arg(exitCode)
      }
    }
  }

  function handleVoiceProgressLine(line) {
    var ev = Model.parseVoiceProgress(line)
    if (!ev.ok) return
    root.calibrationPhase = ev.phase
    if (ev.phase === "recording") {
      root.calibrationElapsed = ev.elapsed
      root.calibrationMaxSeconds = ev.maxSeconds
      root.calibrationSpeechSeconds = ev.speechSeconds
      root.calibrationTargetSeconds = ev.targetSpeechSeconds
      root.calibrationLevel = ev.level
      root.calibrationCanFinish = ev.canFinish
    } else if (ev.phase === "calibrating") {
      root.calibrationSpeechSeconds = ev.speechSeconds
      root.calibrationLevel = 0
    } else if (ev.phase === "done") {
      root.voiceEnrolled = true
      root.voiceEnrolledSeconds = ev.seconds
      root.voiceThreshold = ev.threshold
      root.voiceCommands = ev.commands
      root.calibrationResultThreshold = ev.threshold
      root.calibrationResultMin = ev.scoreMin
      root.calibrationResultMax = ev.scoreMax
      root.hasCalibrationResult = true
    } else if (ev.phase === "error") {
      root.calibrationErr = ev.error
    }
  }

  BoundedProcess {
    id: voiceSettingsProc
    maxStdoutChars: Model.MAX_SETTINGS_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) {
        var problems = Model.parseSettingsProblems(out)
        if (problems.length > 0) {
          root.queuedVoiceThreshold = -1
          root.voicePending = false
          voicePendingFallbackTimer.stop()
          root.lastError = strings.t("error.notApplied").arg(problems.join("; "))
          if (!root.isPreview) root.readStatusFile(true)
          return
        }
        if (root.queuedVoiceThreshold >= 0) {
          root.flushQueuedVoiceThreshold()
          return
        }
        // Re-arm fallback after completion so slow saves (>2.5s) still recover if status.json doesn't rewrite.
        voicePendingFallbackTimer.restart()
        return
      }
      root.queuedVoiceThreshold = -1
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      if (failureReason === "timeout") {
        root.lastError = strings.t("error.commandTimeout")
      } else if (failureReason === "tooLarge") {
        root.lastError = strings.t("error.commandTooLarge")
      } else if (failureReason === "startFailed") {
        root.lastError = strings.t("error.commandStart")
      } else {
        root.lastError = strings.t("error.command").arg(exitCode)
      }
      if (!root.isPreview) root.readStatusFile(true)
    }
  }

  BoundedProcess {
    id: voiceForgetProc
    maxStdoutChars: 2048
    maxStderrChars: Model.MAX_STDERR_CHARS
    abortOnStdoutOverflow: false
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) {
        root.voiceEnrolled = false
        root.voiceEnrolledSeconds = 0
        root.voiceCommands = "anyone"
        if (root.queuedVoiceThreshold >= 0) {
          root.flushQueuedVoiceThreshold()
          return
        }
        voicePendingFallbackTimer.restart()
        return
      }
      root.queuedVoiceThreshold = -1
      root.voicePending = false
      voicePendingFallbackTimer.stop()
      if (failureReason === "timeout") {
        root.lastError = strings.t("error.commandTimeout")
      } else if (failureReason === "startFailed") {
        root.lastError = strings.t("error.commandStart")
      } else {
        var msg = String(err || "").trim()
        root.lastError = msg !== ""
          ? Model.clampString(msg, 160)
          : strings.t("error.command").arg(exitCode)
      }
      if (!root.isPreview) root.readStatusFile(true)
    }
  }

  Process {
    id: enrollProc
    running: false
    stdinEnabled: true
    onStarted: root.calibrationStarted = true
    onRunningChanged: {
      if (!running && !root.calibrationStarted && root.calibrating) {
        root.calibrating = false
        root.calibrationCancelling = false
        root.calibrationOverflowed = false
        root.calibrationStdoutBuf = ""
        root.calibrationStdoutChars = 0
        root.calibrationPhase = ""
        enrollDeadlineTimer.stop()
        enrollKillTimer.stop()
        root.lastError = strings.t("error.voiceCalibrationStart")
      }
    }
    stdout: SplitParser {
      splitMarker: ""
      onRead: function(chunk) {
        if (root.calibrationOverflowed || root.calibrationCancelling) return
        var piece = String(chunk || "")
        root.calibrationStdoutChars += piece.length
        if (root.calibrationStdoutChars > Model.MAX_VOICE_STDOUT_CHARS) {
          root.calibrationOverflowed = true
          root.calibrationStdoutBuf = ""
          enrollDeadlineTimer.stop()
          enrollKillTimer.stop()
          if (enrollProc.running) enrollProc.signal(9)
          return
        }
        var res = Model.consumeBoundedLines(root.calibrationStdoutBuf, piece, Model.MAX_VOICE_LINE_CHARS)
        if (!res.ok) {
          root.calibrationOverflowed = true
          root.calibrationStdoutBuf = ""
          enrollDeadlineTimer.stop()
          enrollKillTimer.stop()
          if (enrollProc.running) enrollProc.signal(9)
          return
        }
        root.calibrationStdoutBuf = res.buffer
        for (var i = 0; i < res.lines.length; i++) {
          root.handleVoiceProgressLine(res.lines[i])
        }
      }
    }
    stderr: SplitParser {
      splitMarker: ""
      onRead: function(chunk) {
        root.calibrationErr = Model.appendTruncated(root.calibrationErr, chunk, Model.MAX_STDERR_CHARS)
      }
    }
    onExited: function(exitCode, exitStatus) {
      var cancelled = root.calibrationCancelling
      var overflowed = root.calibrationOverflowed
      var trailing = root.calibrationStdoutBuf
      if (!cancelled && !overflowed && trailing.trim() !== "") {
        root.handleVoiceProgressLine(trailing)
      }
      var errText = root.calibrationErr.trim()
      root.calibrating = false
      root.calibrationCancelling = false
      root.calibrationOverflowed = false
      root.calibrationStdoutBuf = ""
      root.calibrationStdoutChars = 0
      root.calibrationPhase = ""
      root.calibrationLevel = 0
      root.calibrationErr = ""
      enrollDeadlineTimer.stop()
      enrollKillTimer.stop()
      if (overflowed) {
        root.lastError = strings.t("error.commandTooLarge")
        if (!root.isPreview) root.readStatusFile(true)
      } else if (!cancelled && (exitStatus !== 0 || exitCode !== 0)) {
        root.lastError = errText !== ""
          ? strings.t("error.voiceCalibration").arg(Model.clampString(errText, 160))
          : strings.t("error.command").arg(exitCode)
        if (!root.isPreview) root.readStatusFile(true)
      } else if (!cancelled && !root.isPreview) {
        root.readStatusFile()
      }
    }
  }

  BoundedProcess {
    id: restartProc
    maxStdoutChars: 1024
    maxStderrChars: Model.MAX_STDERR_CHARS
    abortOnStdoutOverflow: false
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (ok) return
      if (failureReason === "timeout") {
        root.lastError = strings.t("error.commandTimeout")
      } else if (failureReason === "startFailed") {
        root.lastError = strings.t("error.commandStart")
      } else {
        root.lastError = strings.t("error.command").arg(exitCode)
      }
    }
  }

  BoundedProcess {
    id: cancelProc
    maxStdoutChars: 1024
    maxStderrChars: Model.MAX_STDERR_CHARS
    abortOnStdoutOverflow: false
    timeoutMs: root.actionTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      var id = root.activeCancelId
      root.activeCancelId = ""
      if (failureReason === "timeout") {
        if (id !== "") root.setJobStopping(id, false)
        root.lastError = strings.t("error.cancelTimeout")
      } else if (failureReason === "startFailed") {
        if (id !== "") root.setJobStopping(id, false)
        root.lastError = strings.t("error.cancelStart")
      } else if (!ok) {
        if (id !== "") root.setJobStopping(id, false)
        var msg = String(err || "").trim()
        root.lastError = msg !== ""
          ? strings.t("error.cancel").arg(Model.clampString(msg, 140))
          : strings.t("error.command").arg(exitCode)
      } else {
        // Start the 15s confirmation window from CLI acceptance, not from enqueue time.
        if (id !== "") root.setJobStopping(id, true)
        if (!root.isPreview) {
          root.popupOpen ? root.refreshHistory() : root.refreshCommands()
          quickRefreshTimer.restart()
        }
      }
      root.pumpCancelQueue()
    }
  }

  BoundedProcess {
    id: commandsProc
    maxStdoutChars: Model.MAX_COMMANDS_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.historyTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (root.commandsGen !== root.binGeneration) return
      if (ok) {
        root.applyCommands(out)
      } else if (failureReason === "timeout") {
        root.lastError = strings.t("error.historyTimeout")
      } else if (failureReason === "tooLarge") {
        root.lastError = strings.t("error.historyTooLarge")
      }
    }
  }

  BoundedProcess {
    id: transcriptProc
    maxStdoutChars: Model.MAX_TRANSCRIPT_BYTES
    maxStderrChars: Model.MAX_STDERR_CHARS
    timeoutMs: root.historyTimeoutMs
    onCompleted: function(ok, exitCode, out, err, failureReason) {
      if (root.transcriptGen !== root.binGeneration) return
      if (ok) {
        root.applyTranscript(out)
      } else if (failureReason === "timeout") {
        root.lastError = strings.t("error.historyTimeout")
      } else if (failureReason === "tooLarge") {
        root.lastError = strings.t("error.historyTooLarge")
      }
    }
  }

  readonly property string localizedStatus: {
    var key = "status." + root.activeState
    var translated = strings.t(key)
    return translated === key ? strings.t("status.idle") : translated
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    active: root.isUrgent || root.calibrating || root.activeState === "listening" || root.activeState === "running"
    tooltipText: root.calibrating
      ? Model.tooltipText("", strings.t("title"), strings.t("status.calibrating"))
      : Model.tooltipText(
          root.isPreview ? "" : root.statusTooltip,
          strings.t("title"),
          root.localizedStatus
        )

    iconComponent: Component {
      SonicDawnIcon {
        zoraState: root.activeState
        reducedMotion: root.reducedMotion
        strokeColor: button.foreground
        accentColor: Commons.Color.accent
        urgentColor: Commons.Color.urgent
      }
    }

    onPressed: function(mouseButton) {
      if (mouseButton === Qt.RightButton) {
        root.togglePause()
      } else {
        root.popupOpen = !root.popupOpen
      }
    }
  }

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    contentWidth: popup.fittedContentWidth(Style.space(368))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(6)

      Row {
        width: parent.width
        spacing: Style.space(10)

        SonicDawnIcon {
          width: Style.space(22)
          height: Style.space(22)
          anchors.verticalCenter: parent.verticalCenter
          zoraState: root.activeState
          reducedMotion: root.reducedMotion
          strokeColor: Commons.Color.popups.text
          accentColor: Commons.Color.accent
          urgentColor: Commons.Color.urgent
        }

        Column {
          width: parent.width - Style.space(32) - (statusToggle.visible ? statusToggle.width + Style.space(10) : 0)
          spacing: Style.space(2)

          Text {
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("title")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.subtitle
            font.bold: true
            elide: Text.ElideRight
          }

          Text {
            width: parent.width
            textFormat: Text.PlainText
            text: {
              var base = root.stateLine !== "" ? root.stateLine : root.localizedStatus
              return root.activeStep !== "" ? base + " · " + root.activeStep : base
            }
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }
        }

        // Green (On) / Yellow (Paused) enable-disable pill in the header
        Rectangle {
          id: statusToggle
          visible: root.zoraRunning && root.pauseEnabled
          anchors.verticalCenter: parent.verticalCenter
          readonly property color pillColor: root.isPaused ? "#e5c07b" : "#38d9a9"
          width: toggleRow.implicitWidth + Style.space(16)
          height: Style.space(24)
          radius: height / 2
          color: toggleMouse.containsMouse ? Qt.rgba(pillColor.r, pillColor.g, pillColor.b, 0.28)
            : Qt.rgba(pillColor.r, pillColor.g, pillColor.b, 0.16)
          border.width: 1
          border.color: pillColor

          Row {
            id: toggleRow
            anchors.centerIn: parent
            spacing: Style.space(6)

            Rectangle {
              width: Style.space(7)
              height: Style.space(7)
              radius: width / 2
              anchors.verticalCenter: parent.verticalCenter
              color: statusToggle.pillColor
            }

            Text {
              textFormat: Text.PlainText
              text: root.isPaused ? strings.t("toggle.paused") : strings.t("toggle.on")
              color: statusToggle.pillColor
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }
          }

          MouseArea {
            id: toggleMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.togglePause()
          }
        }
      }

      Rectangle {
        visible: pauseHourRow.visible || speakRow.visible
        width: parent.width
        height: 1
        color: Commons.Color.popups.border
        opacity: 0.6
      }

      PopupMenuRow {
        id: speakRow
        visible: root.zoraRunning && root.speechKnown
        enabled: root.speechAvailable && !root.speakPending
        text: !root.speechAvailable
          ? strings.t("voice.unavailable")
          : (root.speakReplies ? strings.t("voice.on") : strings.t("voice.off"))
        onTriggered: root.toggleSpeak()
      }

      PopupMenuRow {
        id: pauseHourRow
        visible: root.zoraRunning && root.pauseEnabled && root.showPauseHour && !root.isPaused
        text: strings.t("action.pauseHour")
        onTriggered: {
          root.popupOpen = false
          root.pauseOneHour()
        }
      }

      Rectangle {
        width: parent.width
        height: 1
        color: Commons.Color.popups.border
        opacity: 0.6
      }

      // Tab bar: Executions / Transcript / Voice
      Row {
        width: parent.width
        spacing: Style.space(6)

        Repeater {
          model: [
            { id: "responses", label: strings.t("tab.responses") },
            { id: "transcript", label: strings.t("tab.transcript") },
            { id: "voice", label: strings.t("tab.voice") }
          ]
          delegate: Rectangle {
            required property var modelData
            readonly property bool selected: root.activeTab === modelData.id
            readonly property bool showDot: modelData.id === "voice" && (root.calibrating || (root.voiceEnrolled && root.voiceOwnerOnly))
            width: (column.width - Style.space(12)) / 3
            height: Style.space(26)
            radius: Style.cornerRadius
            color: selected ? Style.hoverFill : "transparent"
            border.width: selected ? 1 : 0
            border.color: Commons.Color.popups.border

            Row {
              anchors.centerIn: parent
              spacing: Style.space(5)

              Rectangle {
                visible: showDot
                width: Style.space(6)
                height: Style.space(6)
                radius: width / 2
                anchors.verticalCenter: parent.verticalCenter
                color: root.calibrating ? "#e5c07b" : "#38d9a9"
              }

              Text {
                anchors.verticalCenter: parent.verticalCenter
                textFormat: Text.PlainText
                text: modelData.label
                color: selected ? Commons.Color.popups.text : Commons.Color.muted
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: selected
              }
            }

            MouseArea {
              anchors.fill: parent
              cursorShape: Qt.PointingHandCursor
              onClicked: root.activeTab = modelData.id
            }
          }
        }
      }

      Flickable {
        id: historyFlick
        width: parent.width
        height: Math.min(Style.space(310), Math.max(Style.space(36), historyContent.implicitHeight))
        contentWidth: width
        contentHeight: historyContent.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        Column {
          id: historyContent
          width: historyFlick.width
          spacing: Style.space(6)

          // Executions view
          Text {
            visible: root.activeTab === "responses" && executionsModel.count === 0
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("empty.responses")
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }

          Repeater {
            model: root.activeTab === "responses" ? executionsModel : null
            delegate: Rectangle {
              required property string execId
              required property string time
              required property string harness
              required property string prompt
              required property string status
              required property string summary
              required property string sessionId
              required property string workspace
              readonly property var itemData: ({
                id: execId,
                time: time,
                harness: harness,
                prompt: prompt,
                status: status,
                summary: summary,
                sessionId: sessionId,
                workspace: workspace
              })
              readonly property bool isActive: Model.isActiveStatus(status)
              readonly property bool isStopped: Model.isCancelledExecution(itemData)
              readonly property bool canStop: Model.canStopExecution(itemData, root.queuedCancelAvailable)
              readonly property bool isStopping: Boolean(root.stoppingJobs[execId])
              readonly property bool canInspect: Model.canInspectExecution(itemData, root.traceAvailable)

              width: historyContent.width
              height: execCol.implicitHeight + Style.space(12)
              radius: Style.cornerRadius
              color: isActive
                ? Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.08)
                : Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.03)
              border.width: isActive ? 1 : 0
              border.color: Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.35)

              Column {
                id: execCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: parent.top
                anchors.margins: Style.space(6)
                spacing: Style.space(3)

                Item {
                  width: parent.width
                  height: Math.max(metaText.implicitHeight, execActions.implicitHeight)

                  Text {
                    id: metaText
                    anchors.left: parent.left
                    anchors.right: execActions.left
                    anchors.rightMargin: Style.space(6)
                    anchors.verticalCenter: parent.verticalCenter
                    textFormat: Text.PlainText
                    elide: Text.ElideRight
                    text: Model.formatExecutionMeta(itemData, root.executionStatusLabel(itemData))
                    color: isStopped ? Commons.Color.muted
                      : (status === "failed" || status === "ambiguous" ? Commons.Color.urgent
                      : (isActive ? Commons.Color.accent : Commons.Color.muted))
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                  }

                  Row {
                    id: execActions
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: Style.space(4)

                    Rectangle {
                      visible: canInspect
                      width: traceRow.implicitWidth + Style.space(10)
                      height: Style.space(20)
                      radius: Style.cornerRadius
                      color: traceMouse.containsMouse
                        ? Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.24)
                        : Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.08)
                      border.width: 1
                      border.color: traceMouse.containsMouse
                        ? Commons.Color.accent
                        : Qt.rgba(Commons.Color.popups.border.r, Commons.Color.popups.border.g, Commons.Color.popups.border.b, 0.8)

                      Row {
                        id: traceRow
                        anchors.centerIn: parent
                        spacing: Style.space(3)

                        Text {
                          anchors.verticalCenter: parent.verticalCenter
                          textFormat: Text.PlainText
                          text: "\u{F018D}"
                          color: traceMouse.containsMouse ? Commons.Color.accent : Commons.Color.popups.text
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                        }

                        Text {
                          anchors.verticalCenter: parent.verticalCenter
                          textFormat: Text.PlainText
                          text: strings.t("action.trace")
                          color: traceMouse.containsMouse ? Commons.Color.accent : Commons.Color.popups.text
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                          font.bold: isActive
                        }
                      }

                      MouseArea {
                        id: traceMouse
                        anchors.fill: parent
                        hoverEnabled: true
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.openTrace(itemData)
                      }
                    }

                    Rectangle {
                      visible: canStop
                      enabled: !isStopping
                      opacity: isStopping ? 0.65 : 1.0
                      width: stopRow.implicitWidth + Style.space(10)
                      height: Style.space(20)
                      radius: Style.cornerRadius
                      color: stopMouse.containsMouse && !isStopping
                        ? Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.28)
                        : Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.14)
                      border.width: 1
                      border.color: Commons.Color.urgent

                      Row {
                        id: stopRow
                        anchors.centerIn: parent
                        spacing: Style.space(3)

                        Text {
                          visible: !isStopping
                          anchors.verticalCenter: parent.verticalCenter
                          textFormat: Text.PlainText
                          text: "\u{F04DB}"
                          color: Commons.Color.urgent
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                        }

                        Text {
                          anchors.verticalCenter: parent.verticalCenter
                          textFormat: Text.PlainText
                          text: isStopping ? strings.t("action.stopping") : strings.t("action.stop")
                          color: Commons.Color.urgent
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                          font.bold: true
                        }
                      }

                      MouseArea {
                        id: stopMouse
                        anchors.fill: parent
                        hoverEnabled: true
                        enabled: !isStopping
                        cursorShape: isStopping ? Qt.ArrowCursor : Qt.PointingHandCursor
                        onClicked: root.cancelJob(itemData)
                      }
                    }
                  }
                }

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: prompt
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                  wrapMode: Text.WordWrap
                  maximumLineCount: 2
                  elide: Text.ElideRight
                }

                Text {
                  visible: summary !== "" && !isStopped
                  width: parent.width
                  textFormat: Text.PlainText
                  text: summary
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                  maximumLineCount: 4
                  elide: Text.ElideRight
                }
              }
            }
          }

          // Transcript view
          Text {
            visible: root.activeTab === "transcript" && root.recentTranscript.length === 0
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("empty.transcript")
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }

          Repeater {
            model: root.activeTab === "transcript" ? root.recentTranscript : []
            delegate: Column {
              required property var modelData
              readonly property string spk: String(modelData.speaker || "unknown")
              readonly property bool hasSpeaker: spk === "me" || spk === "them" || spk === "mixed"
              readonly property color spkColor: root.speakerColor(spk)
              width: historyContent.width
              spacing: Style.space(2)

              Row {
                visible: modelData.time !== "" || hasSpeaker
                spacing: Style.space(6)

                Text {
                  visible: modelData.time !== ""
                  anchors.verticalCenter: parent.verticalCenter
                  textFormat: Text.PlainText
                  text: modelData.time
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                }

                Rectangle {
                  visible: hasSpeaker
                  anchors.verticalCenter: parent.verticalCenter
                  width: spkLabel.implicitWidth + Style.space(8)
                  height: Style.space(16)
                  radius: height / 2
                  color: Qt.rgba(spkColor.r, spkColor.g, spkColor.b, 0.16)
                  border.width: 1
                  border.color: Qt.rgba(spkColor.r, spkColor.g, spkColor.b, 0.65)

                  Text {
                    id: spkLabel
                    anchors.centerIn: parent
                    textFormat: Text.PlainText
                    text: root.speakerLabel(spk)
                    color: spkColor
                    font.family: Style.font.family
                    font.pixelSize: Math.max(9, Style.font.caption - 1)
                    font.bold: true
                  }
                }
              }

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: modelData.text
                color: Commons.Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                wrapMode: Text.WordWrap
                maximumLineCount: 3
                elide: Text.ElideRight
              }
            }
          }

          // Voice calibration & Me-vs-Them settings view
          Column {
            visible: root.activeTab === "voice"
            width: historyContent.width
            spacing: Style.space(8)

            // Live calibration card while calibrating
            Rectangle {
              visible: root.calibrating
              width: parent.width
              height: calCol.implicitHeight + Style.space(16)
              radius: Style.cornerRadius
              color: Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.08)
              border.width: 1
              border.color: Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.45)

              Column {
                id: calCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: parent.top
                anchors.margins: Style.space(8)
                spacing: Style.space(8)

                Row {
                  width: parent.width
                  spacing: Style.space(6)

                  Rectangle {
                    width: Style.space(8)
                    height: Style.space(8)
                    radius: width / 2
                    anchors.verticalCenter: parent.verticalCenter
                    color: root.calibrationCanFinish ? "#38d9a9" : Commons.Color.accent
                  }

                  Text {
                    width: parent.width - Style.space(14)
                    textFormat: Text.PlainText
                    text: root.calibrationPhase === "downloading"
                      ? strings.t("voiceId.downloading")
                      : (root.calibrationPhase === "calibrating"
                        ? strings.t("voiceId.computing")
                        : strings.t("voiceId.recording"))
                    color: Commons.Color.popups.text
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                    wrapMode: Text.WordWrap
                  }
                }

                Rectangle {
                  visible: root.calibrationPhase === "recording"
                  width: parent.width
                  height: promptCol.implicitHeight + Style.space(12)
                  radius: Style.cornerRadius
                  color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.05)

                  Column {
                    id: promptCol
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.top: parent.top
                    anchors.margins: Style.space(6)
                    spacing: Style.space(4)

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      text: strings.t("voiceId.promptHeader")
                      color: Commons.Color.muted
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      wrapMode: Text.WordWrap
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      text: strings.t("voiceId.promptLine1")
                      color: Commons.Color.popups.text
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      wrapMode: Text.WordWrap
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      text: strings.t("voiceId.promptLine2")
                      color: Commons.Color.popups.text
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      wrapMode: Text.WordWrap
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      text: strings.t("voiceId.promptLine3")
                      color: Commons.Color.muted
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      wrapMode: Text.WordWrap
                    }
                  }
                }

                // Live microphone level meter
                Row {
                  visible: root.calibrationPhase === "recording"
                  width: parent.width
                  spacing: Style.space(8)

                  Text {
                    id: micMeterLabel
                    anchors.verticalCenter: parent.verticalCenter
                    textFormat: Text.PlainText
                    text: strings.t("voiceId.micLabel")
                    color: Commons.Color.muted
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                  }

                  Rectangle {
                    anchors.verticalCenter: parent.verticalCenter
                    width: parent.width - micMeterLabel.implicitWidth - Style.space(8)
                    height: Style.space(6)
                    radius: height / 2
                    color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.12)

                    Rectangle {
                      anchors.left: parent.left
                      anchors.top: parent.top
                      anchors.bottom: parent.bottom
                      radius: parent.radius
                      width: parent.width * Math.max(0, Math.min(1, root.calibrationLevel))
                      color: Commons.Color.accent

                      Behavior on width {
                        NumberAnimation { duration: Style.duration(90); easing.type: Easing.OutCubic }
                      }
                    }
                  }
                }

                // Speech seconds progress bar
                Column {
                  visible: root.calibrationPhase === "recording"
                  width: parent.width
                  spacing: Style.space(3)

                  Rectangle {
                    width: parent.width
                    height: Style.space(7)
                    radius: height / 2
                    color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.12)

                    Rectangle {
                      anchors.left: parent.left
                      anchors.top: parent.top
                      anchors.bottom: parent.bottom
                      radius: parent.radius
                      width: parent.width * Math.max(0, Math.min(1, root.calibrationSpeechSeconds / Math.max(1, root.calibrationTargetSeconds)))
                      color: root.calibrationCanFinish ? "#38d9a9" : Commons.Color.accent

                      Behavior on width {
                        NumberAnimation { duration: Style.duration(120); easing.type: Easing.OutCubic }
                      }
                    }
                  }

                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: strings.t("voiceId.progress")
                      .arg(Commons.I18n.formatNumber(root.calibrationSpeechSeconds, 1))
                      .arg(Commons.I18n.formatNumber(root.calibrationTargetSeconds, 0))
                      .arg(Commons.I18n.formatNumber(Math.max(0, Math.ceil(root.calibrationMaxSeconds - root.calibrationElapsed)), 0))
                    color: Commons.Color.muted
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                  }
                }

                Row {
                  spacing: Style.space(6)

                  Rectangle {
                    visible: root.calibrationPhase === "recording"
                    enabled: root.calibrationCanFinish
                    opacity: enabled ? 1.0 : 0.45
                    width: finishLabel.implicitWidth + Style.space(14)
                    height: Style.space(24)
                    radius: Style.cornerRadius
                    color: finishMouse.containsMouse && enabled
                      ? Qt.rgba(0.22, 0.85, 0.66, 0.30)
                      : Qt.rgba(0.22, 0.85, 0.66, 0.16)
                    border.width: 1
                    border.color: "#38d9a9"

                    Text {
                      id: finishLabel
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: strings.t("voiceId.finishNow")
                      color: "#38d9a9"
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      font.bold: true
                    }

                    MouseArea {
                      id: finishMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      enabled: root.calibrationCanFinish
                      cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                      onClicked: root.finishCalibration()
                    }
                  }

                  Rectangle {
                    enabled: !root.calibrationCancelling
                    opacity: enabled ? 1.0 : 0.6
                    width: cancelCalLabel.implicitWidth + Style.space(14)
                    height: Style.space(24)
                    radius: Style.cornerRadius
                    color: cancelCalMouse.containsMouse && enabled
                      ? Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.24)
                      : Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.12)
                    border.width: 1
                    border.color: Commons.Color.urgent

                    Text {
                      id: cancelCalLabel
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: root.calibrationCancelling ? strings.t("voiceId.cancelling") : strings.t("voiceId.cancel")
                      color: Commons.Color.urgent
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      font.bold: true
                    }

                    MouseArea {
                      id: cancelCalMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      enabled: !root.calibrationCancelling
                      cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                      onClicked: root.cancelCalibration()
                    }
                  }
                }
              }
            }

            // Profile card when not calibrating
            Rectangle {
              visible: !root.calibrating
              width: parent.width
              height: profileCol.implicitHeight + Style.space(14)
              radius: Style.cornerRadius
              color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.03)
              border.width: 1
              border.color: Qt.rgba(Commons.Color.popups.border.r, Commons.Color.popups.border.g, Commons.Color.popups.border.b, 0.6)

              Column {
                id: profileCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: parent.top
                anchors.margins: Style.space(7)
                spacing: Style.space(6)

                Item {
                  width: parent.width
                  height: Math.max(profileTitle.implicitHeight, profileBadge.height)

                  Text {
                    id: profileTitle
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    textFormat: Text.PlainText
                    text: strings.t("voiceId.title")
                    color: Commons.Color.popups.text
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                  }

                  Rectangle {
                    id: profileBadge
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    readonly property color badgeColor: root.voiceEnrolled ? "#38d9a9" : Commons.Color.muted
                    width: profileBadgeText.implicitWidth + Style.space(10)
                    height: Style.space(18)
                    radius: height / 2
                    color: Qt.rgba(badgeColor.r, badgeColor.g, badgeColor.b, 0.16)
                    border.width: 1
                    border.color: Qt.rgba(badgeColor.r, badgeColor.g, badgeColor.b, 0.7)

                    Text {
                      id: profileBadgeText
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: root.voiceEnrolled
                        ? strings.t("voiceId.calibratedBadge")
                        : strings.t("voiceId.uncalibratedBadge")
                      color: profileBadge.badgeColor
                      font.family: Style.font.family
                      font.pixelSize: Math.max(9, Style.font.caption - 1)
                      font.bold: true
                    }
                  }
                }

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: !root.voiceAvailable
                    ? strings.t("voiceId.unsupported")
                    : (root.voiceEnrolled
                      ? strings.t("voiceId.calibratedDesc").arg(Commons.I18n.formatNumber(Math.round(root.voiceEnrolledSeconds), 0))
                      : strings.t("voiceId.uncalibratedDesc"))
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }

                Text {
                  visible: root.hasCalibrationResult
                  width: parent.width
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.doneSummary")
                    .arg(Commons.I18n.formatNumber(root.calibrationResultThreshold, 2))
                    .arg(Commons.I18n.formatNumber(root.calibrationResultMin, 2))
                    .arg(Commons.I18n.formatNumber(root.calibrationResultMax, 2))
                  color: "#38d9a9"
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }

                Row {
                  spacing: Style.space(6)

                  Rectangle {
                    enabled: root.voiceAvailable && !root.voicePending
                    opacity: enabled ? 1.0 : 0.45
                    width: calBtnText.implicitWidth + Style.space(14)
                    height: Style.space(24)
                    radius: Style.cornerRadius
                    color: calBtnMouse.containsMouse && enabled
                      ? Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.28)
                      : Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.16)
                    border.width: 1
                    border.color: Commons.Color.accent

                    Text {
                      id: calBtnText
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: root.voiceEnrolled ? strings.t("voiceId.recalibrate") : strings.t("voiceId.calibrate")
                      color: Commons.Color.accent
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      font.bold: true
                    }

                    MouseArea {
                      id: calBtnMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      enabled: root.voiceAvailable && !root.voicePending
                      cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                      onClicked: root.startCalibration()
                    }
                  }

                  Rectangle {
                    visible: root.voiceEnrolled && root.voiceAvailable
                    enabled: !root.voicePending
                    opacity: enabled ? 1.0 : 0.45
                    width: forgetBtnText.implicitWidth + Style.space(12)
                    height: Style.space(24)
                    radius: Style.cornerRadius
                    color: root.confirmForget
                      ? Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.22)
                      : (forgetBtnMouse.containsMouse
                        ? Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.12)
                        : Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.05))
                    border.width: 1
                    border.color: root.confirmForget
                      ? Commons.Color.urgent
                      : Qt.rgba(Commons.Color.popups.border.r, Commons.Color.popups.border.g, Commons.Color.popups.border.b, 0.8)

                    Text {
                      id: forgetBtnText
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: root.confirmForget ? strings.t("voiceId.confirmForget") : strings.t("voiceId.forget")
                      color: root.confirmForget ? Commons.Color.urgent : Commons.Color.popups.text
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      font.bold: root.confirmForget
                    }

                    MouseArea {
                      id: forgetBtnMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      enabled: !root.voicePending
                      cursorShape: Qt.PointingHandCursor
                      onClicked: {
                        if (root.confirmForget) {
                          root.forgetVoice()
                        } else {
                          root.confirmForget = true
                          confirmForgetTimer.restart()
                        }
                      }
                    }
                  }
                }
              }
            }

            // Only My Voice toggle
            Item {
              visible: !root.calibrating
              width: parent.width
              height: Math.max(ownerTextCol.implicitHeight, ownerSwitch.implicitHeight)

              Column {
                id: ownerTextCol
                anchors.left: parent.left
                anchors.right: ownerSwitch.left
                anchors.rightMargin: Style.space(8)
                anchors.verticalCenter: parent.verticalCenter
                spacing: Style.space(1)

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.ownerOnly")
                  color: (root.voiceEnrolled || root.voiceOwnerOnly) ? Commons.Color.popups.text : Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                }

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: !root.voiceEnrolled && !root.voiceOwnerOnly
                    ? strings.t("voiceId.ownerOnlyNeedProfile")
                    : (root.voiceOwnerOnly ? strings.t("voiceId.ownerOnlyOn") : strings.t("voiceId.ownerOnlyOff"))
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }
              }

              ToggleSwitch {
                id: ownerSwitch
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                trackHeight: Style.space(20)
                checked: root.voiceOwnerOnly
                busy: root.voicePending
                interactive: (root.isPreview || root.zoraRunning) && root.voiceAvailable && (root.voiceEnrolled || root.voiceOwnerOnly)
                opacity: interactive ? 1.0 : 0.45
                onToggled: root.toggleOwnerOnly()
              }
            }

            // Match threshold slider
            Column {
              visible: !root.calibrating && (root.voiceEnrolled || root.voiceOwnerOnly)
              width: parent.width
              spacing: Style.space(2)

              Item {
                width: parent.width
                height: Math.max(thLabel.implicitHeight, thVal.implicitHeight)

                Text {
                  id: thLabel
                  anchors.left: parent.left
                  anchors.verticalCenter: parent.verticalCenter
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.threshold")
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                }

                Text {
                  id: thVal
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  textFormat: Text.PlainText
                  text: Commons.I18n.formatNumber(thresholdSlider.liveValue, 2)
                  color: Commons.Color.accent
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                }
              }

              PanelSlider {
                id: thresholdSlider
                width: parent.width
                bar: root.bar
                minimum: 0.10
                maximum: 0.80
                step: 0.05
                value: root.voiceThreshold
                fillColor: Commons.Color.accent
                knobColor: Commons.Color.popups.text
                onReleased: function(v) { root.setVoiceThreshold(v) }
              }

              Item {
                width: parent.width
                height: looserHint.implicitHeight

                Text {
                  id: looserHint
                  anchors.left: parent.left
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.looser")
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Math.max(9, Style.font.caption - 1)
                }

                Text {
                  anchors.right: parent.right
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.stricter")
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Math.max(9, Style.font.caption - 1)
                }
              }
            }

            // Block while media plays toggle
            Item {
              visible: !root.calibrating
              width: parent.width
              height: Math.max(mediaTextCol.implicitHeight, mediaSwitch.implicitHeight)

              Column {
                id: mediaTextCol
                anchors.left: parent.left
                anchors.right: mediaSwitch.left
                anchors.rightMargin: Style.space(8)
                anchors.verticalCenter: parent.verticalCenter
                spacing: Style.space(1)

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.blockMedia")
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                }

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: strings.t("voiceId.blockMediaDesc")
                  color: Commons.Color.muted
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }
              }

              ToggleSwitch {
                id: mediaSwitch
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                trackHeight: Style.space(20)
                checked: root.voiceBlockWhilePlaying
                busy: root.voicePending
                interactive: root.isPreview || root.zoraRunning
                opacity: interactive ? 1.0 : 0.45
                onToggled: root.toggleBlockWhilePlaying()
              }
            }
          }
        }
      }

      Rectangle {
        width: parent.width
        height: 1
        color: Commons.Color.popups.border
        opacity: 0.6
      }

      PopupMenuRow {
        text: strings.t("action.restart")
        onTriggered: {
          root.popupOpen = false
          root.restartService()
        }
      }

      Text {
        visible: root.lastError !== ""
        width: parent.width
        textFormat: Text.PlainText
        text: root.lastError
        color: Commons.Color.urgent
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
        wrapMode: Text.WordWrap
      }

      Text {
        width: parent.width
        textFormat: Text.PlainText
        text: strings.t("hint.rightClick")
        color: Commons.Color.muted
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
        opacity: 0.75
      }
    }
  }
}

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
  property string activeStep: ""
  property var recentResponses: []
  property var recentTranscript: []
  property var stoppingJobs: ({})
  property var pendingCancels: []
  property string activeCancelId: ""
  property string activeTab: "responses"
  property string lastError: ""
  property bool popupOpen: false
  readonly property bool opened: popupOpen

  readonly property string homeDir: Quickshell.env("HOME") || ""
  readonly property string stateDir: Quickshell.env("XDG_STATE_HOME") || (homeDir + "/.local/state")
  readonly property string configuredStatusPath: String(root.setting("statusFile", "") || "").trim()
  readonly property string statusPath: configuredStatusPath !== "" ? configuredStatusPath : (stateDir + "/zora/status.json")
  readonly property string configuredZoradBin: String(root.setting("zorad", "") || "").trim()
  property string resolvedZoradBin: ""
  readonly property string zoradBin: configuredZoradBin !== ""
    ? configuredZoradBin
    : (resolvedZoradBin !== "" ? resolvedZoradBin : (homeDir + "/.local/bin/zorad"))
  readonly property string zoradConfig: String(root.setting("zoradConfig", "") || "").trim()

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

  Component.onCompleted: resolveZorad()
  onConfiguredZoradBinChanged: resolveZorad()

  onPopupOpenChanged: {
    if (popupOpen && !isPreview) refreshHistory()
  }

  function resolveZorad() {
    if (configuredZoradBin !== "" || resolveProc.running) return
    resolveProc.command = [
      "bash", "-c",
      'for c in "$HOME/.local/bin/zorad" "$(command -v zorad 2>/dev/null)"; do ' +
        '[ -n "$c" ] && [ -x "$c" ] && { printf "%s\\n" "$c"; exit 0; }; ' +
      'done'
    ]
    resolveProc.running = true
  }

  function formatTime(unixSeconds) {
    var s = Number(unixSeconds)
    if (!isFinite(s) || s <= 0) return ""
    var d = new Date(s * 1000)
    return d.toLocaleTimeString(Qt.locale(Commons.I18n.formatLocale), "HH:mm")
  }

  function zoradCmd(args) {
    return Model.buildZoradCommand(root.zoradBin, root.zoradConfig, args)
  }

  function applyStatus(raw) {
    var parsed = Model.parseStatus(raw)
    if (!parsed.ok) return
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
    root.activeStep = parsed.activeStep
    root.lastError = ""
    retryTimer.stop()
  }

  function applyCommands(raw) {
    var parsed = Model.parseCommands(raw, formatTime)
    if (!parsed.ok) return
    root.recentResponses = parsed.items
    // Clear stopping flags once a job leaves active state or disappears from recent results.
    var activeIds = {}
    for (var i = 0; i < parsed.items.length; i++) {
      if (Model.isActiveStatus(parsed.items[i].status) && parsed.items[i].id !== "") {
        activeIds[parsed.items[i].id] = true
      }
    }
    var changed = false
    var next = {}
    for (var key in root.stoppingJobs) {
      if (root.stoppingJobs[key] && activeIds[key]) {
        next[key] = true
      } else if (root.stoppingJobs[key]) {
        changed = true
      }
    }
    if (changed) root.stoppingJobs = next
  }

  function applyTranscript(raw) {
    var parsed = Model.parseTranscript(raw, formatTime)
    if (parsed.ok) root.recentTranscript = parsed.items
  }

  function refreshHistory() {
    if (!commandsProc.running) {
      commandsProc.command = zoradCmd(["commands", "--since", "24h", "--json"])
      commandsProc.running = true
    }
    if (!transcriptProc.running) {
      transcriptProc.command = zoradCmd(["transcript", "--since", "1h", "--last", "15", "--json"])
      transcriptProc.running = true
    }
  }

  function runZorad(args) {
    if (cmdProc.running) return false
    root.lastError = ""
    cmdProc.command = zoradCmd(args)
    cmdProc.running = true
    return true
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
    speakProc.command = zoradCmd(["settings", "set", JSON.stringify({ speakReplies: next })])
    speakProc.running = true
    return true
  }

  function restartService() {
    if (restartProc.running) return false
    root.lastError = ""
    restartProc.running = true
    return true
  }

  function setJobStopping(jobId, stopping) {
    var next = Object.assign({}, root.stoppingJobs)
    if (stopping) {
      next[jobId] = true
    } else {
      delete next[jobId]
    }
    root.stoppingJobs = next
  }

  function pumpCancelQueue() {
    if (cancelProc.running || root.pendingCancels.length === 0) return
    var nextId = root.pendingCancels[0]
    root.pendingCancels = root.pendingCancels.slice(1)
    var cmd = Model.buildCancelJobCommand(root.zoradBin, root.zoradConfig, nextId)
    if (cmd.length === 0) {
      setJobStopping(nextId, false)
      pumpCancelQueue()
      return
    }
    root.activeCancelId = nextId
    cancelProc.command = cmd
    cancelProc.running = true
  }

  function cancelJobById(jobId) {
    var id = String(jobId || "").trim()
    if (!Model.validJobId(id)) return false
    if (root.stoppingJobs[id]) return true
    root.lastError = ""
    setJobStopping(id, true)
    root.pendingCancels = root.pendingCancels.concat([id])
    pumpCancelQueue()
    return true
  }

  function cancelJob(item) {
    if (!Model.canStopExecution(item)) return false
    return cancelJobById(item.id)
  }

  function openTraceById(jobId) {
    var id = String(jobId || "").trim()
    var cmd = Model.buildTraceLaunchCommand(root.zoradBin, root.zoradConfig, id)
    if (cmd.length === 0) return false
    root.lastError = ""
    root.popupOpen = false
    Commons.Util.execArgv(cmd)
    return true
  }

  function openTrace(item) {
    if (!Model.canInspectExecution(item)) return false
    return openTraceById(item.id)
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
    function restart(): string { return root.restartService() ? "ok" : "unavailable" }
    function cancel(jobId: string): string { return root.cancelJobById(jobId) ? "ok" : "invalid" }
    function trace(jobId: string): string { return root.openTraceById(jobId) ? "ok" : "invalid" }
    function status(): string {
      return JSON.stringify({
        state: root.activeState,
        running: root.zoraRunning,
        paused: root.isPaused,
        speakReplies: root.speakReplies,
        speechAvailable: root.speechAvailable,
        activeStep: root.activeStep,
        stateLine: root.stateLine
      })
    }
  }

  // Live refresh only while the popup is open (zero polling when closed).
  Timer {
    id: liveHistoryTimer
    interval: 2000
    repeat: true
    running: root.popupOpen && !root.isPreview
    onTriggered: root.refreshHistory()
  }

  // Quick follow-up refresh after stopping a job so the status flips promptly.
  Timer {
    id: quickRefreshTimer
    interval: 400
    repeat: false
    onTriggered: {
      if (root.popupOpen && !root.isPreview) root.refreshHistory()
    }
  }

  // Bounded retry if the status file or its parent directory didn't exist at startup.
  Timer {
    id: retryTimer
    interval: 10000
    repeat: true
    onTriggered: statusFile.reload()
  }

  FileView {
    id: statusFile
    path: root.statusPath
    watchChanges: true
    onLoaded: root.applyStatus(text())
    onFileChanged: reload()
    onLoadFailed: {
      root.zoraRunning = false
      root.zoraPaused = false
      root.zoraState = "stopped"
      root.pauseEnabled = false
      root.showPauseHour = false
      root.speechKnown = false
      root.activeStep = ""
      root.stateLine = ""
      root.statusTooltip = ""
      if (!retryTimer.running) retryTimer.start()
    }
  }

  Process {
    id: resolveProc
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var resolved = String(text || "").trim()
        if (resolved.length > 0) root.resolvedZoradBin = resolved
      }
    }
  }

  Process {
    id: cmdProc
    running: false
    onExited: function(code) {
      if (code !== 0) root.lastError = strings.t("error.command").arg(code)
    }
  }

  Process {
    id: speakProc
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var problems = Model.parseSettingsProblems(text)
        if (problems.length > 0) {
          root.speakPending = false
          root.lastError = strings.t("error.notApplied").arg(problems.join("; "))
        }
      }
    }
    onExited: function(code) {
      if (code !== 0) {
        root.speakPending = false
        root.lastError = strings.t("error.command").arg(code)
      }
    }
  }

  Process {
    id: restartProc
    running: false
    command: ["systemctl", "--user", "--no-block", "restart", "zora.service"]
    onExited: function(code) {
      if (code !== 0) root.lastError = strings.t("error.command").arg(code)
    }
  }

  Process {
    id: cancelProc
    running: false
    property string errText: ""
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: cancelProc.errText = String(text || "").trim()
    }
    onExited: function(code) {
      var id = root.activeCancelId
      root.activeCancelId = ""
      var msg = cancelProc.errText
      cancelProc.errText = ""
      if (code !== 0) {
        if (id !== "") root.setJobStopping(id, false)
        root.lastError = msg !== ""
          ? strings.t("error.cancel").arg(Model.clampString(msg, 140))
          : strings.t("error.command").arg(code)
      } else {
        if (root.popupOpen && !root.isPreview) {
          root.refreshHistory()
          quickRefreshTimer.restart()
        }
      }
      root.pumpCancelQueue()
    }
  }

  Process {
    id: commandsProc
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyCommands(text)
    }
  }

  Process {
    id: transcriptProc
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyTranscript(text)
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
    active: root.isUrgent || root.activeState === "listening" || root.activeState === "running"
    tooltipText: Model.tooltipText(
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

      // Tab bar: Executions / Transcript
      Row {
        width: parent.width
        spacing: Style.space(6)

        Repeater {
          model: [
            { id: "responses", label: strings.t("tab.responses") },
            { id: "transcript", label: strings.t("tab.transcript") }
          ]
          delegate: Rectangle {
            required property var modelData
            readonly property bool selected: root.activeTab === modelData.id
            width: (column.width - Style.space(6)) / 2
            height: Style.space(26)
            radius: Style.cornerRadius
            color: selected ? Style.hoverFill : "transparent"
            border.width: selected ? 1 : 0
            border.color: Commons.Color.popups.border

            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: modelData.label
              color: selected ? Commons.Color.popups.text : Commons.Color.muted
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: selected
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
        height: Math.min(Style.space(260), Math.max(Style.space(36), historyContent.implicitHeight))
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
            visible: root.activeTab === "responses" && root.recentResponses.length === 0
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("empty.responses")
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }

          Repeater {
            model: root.activeTab === "responses" ? root.recentResponses : []
            delegate: Rectangle {
              required property var modelData
              readonly property bool isActive: Model.isActiveStatus(modelData.status)
              readonly property bool isStopped: Model.isCancelledExecution(modelData)
              readonly property bool canStop: Model.canStopExecution(modelData)
              readonly property bool isStopping: Boolean(root.stoppingJobs[modelData.id])
              readonly property bool canInspect: Model.canInspectExecution(modelData)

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
                    text: Model.formatExecutionMeta(modelData, root.executionStatusLabel(modelData))
                    color: isStopped ? Commons.Color.muted
                      : (modelData.status === "failed" || modelData.status === "ambiguous" ? Commons.Color.urgent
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
                        onClicked: root.openTrace(modelData)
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
                        onClicked: root.cancelJob(modelData)
                      }
                    }
                  }
                }

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: modelData.prompt
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: true
                  wrapMode: Text.WordWrap
                  maximumLineCount: 2
                  elide: Text.ElideRight
                }

                Text {
                  visible: modelData.summary !== "" && !isStopped
                  width: parent.width
                  textFormat: Text.PlainText
                  text: modelData.summary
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
            delegate: Text {
              required property var modelData
              width: historyContent.width
              textFormat: Text.PlainText
              text: (modelData.time !== "" ? modelData.time + "  " : "") + modelData.text
              color: Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
              maximumLineCount: 3
              elide: Text.ElideRight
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

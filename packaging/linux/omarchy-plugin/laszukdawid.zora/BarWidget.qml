import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "laszukdawid.zora"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // Live state from zora-desktop's status.json; can also be overridden via
  // `omarchy agent look plugin --set previewState=paused` for visual inspection.
  property string zoraState: "stopped"
  property string previewState: ""
  readonly property string activeState: previewState !== "" ? previewState : zoraState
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
  property string activeTab: "responses"
  property string lastError: ""
  property bool popupOpen: false

  readonly property string homeDir: Quickshell.env("HOME") || ""
  readonly property string stateDir: Quickshell.env("XDG_STATE_HOME") || (homeDir + "/.local/state")
  readonly property string statusPath: String(root.setting("statusFile", stateDir + "/zora/status.json"))
  readonly property string zoradBin: String(root.setting("zorad", homeDir + "/.local/bin/zorad"))
  readonly property string zoradConfig: String(root.setting("zoradConfig", ""))

  readonly property bool isPaused: previewState !== "" ? previewState === "paused" : zoraPaused
  readonly property bool isUrgent: activeState === "failed" || activeState === "degraded"
  readonly property bool reducedMotion: Style.reduceMotion || root.underFullscreen

  function close() {
    popupOpen = false
  }

  onPopupOpenChanged: {
    if (popupOpen) refreshHistory()
  }

  // Neutralize markup before passing dynamic text to Omarchy-owned sinks (e.g. tooltip).
  function plainText(value) {
    return String(value || "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .slice(0, 240)
  }

  function formatTime(unixSeconds) {
    var s = Number(unixSeconds)
    if (!isFinite(s) || s <= 0) return ""
    var d = new Date(s * 1000)
    return d.toLocaleTimeString(Qt.locale(Commons.I18n.formatLocale), "HH:mm")
  }

  function zoradCmd(args) {
    var cmd = [root.zoradBin]
    if (root.zoradConfig !== "") cmd.push("--config", root.zoradConfig)
    return cmd.concat(args)
  }

  function applyStatus(raw) {
    if (!raw || raw.length > 65536) return
    try {
      var data = JSON.parse(raw)
      if (!data || typeof data !== "object") return
      var allowed = {
        idle: true, paused: true, listening: true, running: true,
        done: true, failed: true, degraded: true, stopped: true
      }
      var nextIcon = String(data.icon || "stopped")
      if (allowed[nextIcon]) root.zoraState = nextIcon
      root.zoraRunning = data.running === true
      root.zoraPaused = typeof data.paused === "boolean" ? data.paused : (nextIcon === "paused")
      root.stateLine = String(data.stateLine || "").slice(0, 160)
      root.statusTooltip = String(data.tooltip || "").slice(0, 240)
      root.pauseEnabled = data.pauseEnabled === true
      root.showPauseHour = data.showPauseHour === true
      if (typeof data.speakReplies === "boolean") {
        root.speakReplies = data.speakReplies
        root.speechKnown = true
        root.speakPending = false
      } else {
        root.speechKnown = false
      }
      root.speechAvailable = data.speechAvailable !== false
      root.activeStep = typeof data.activeStep === "string" ? data.activeStep.slice(0, 120) : ""
      root.lastError = ""
      retryTimer.stop()
    } catch (e) {
      // Ignore partial writes; FileView re-fires once the atomic rename lands.
    }
  }

  function applyCommands(raw) {
    if (!raw || raw.length > 524288) return
    try {
      var data = JSON.parse(raw)
      var list = Array.isArray(data && data.commands) ? data.commands : []
      var out = []
      var start = Math.max(0, list.length - 10)
      for (var i = list.length - 1; i >= start; i--) {
        var c = list[i]
        if (!c || typeof c !== "object") continue
        out.push({
          time: formatTime(c.finished_at || c.captured_at),
          harness: String(c.harness || "").slice(0, 24),
          prompt: String(c.text || "").trim().slice(0, 120),
          status: String(c.status || "").slice(0, 24),
          summary: String(c.summary || c.error || "").trim().slice(0, 320)
        })
      }
      root.recentResponses = out
    } catch (e) {
    }
  }

  function applyTranscript(raw) {
    if (!raw || raw.length > 262144) return
    try {
      var data = JSON.parse(raw)
      var segs = Array.isArray(data && data.segments) ? data.segments : []
      var out = []
      for (var i = segs.length - 1; i >= 0 && out.length < 15; i--) {
        var s = segs[i]
        if (!s || typeof s !== "object") continue
        var text = String(s.text || "").trim().slice(0, 200)
        if (text.length === 0) continue
        out.push({
          time: formatTime(s.start),
          text: text
        })
      }
      root.recentTranscript = out
    } catch (e) {
    }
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
    if (cmdProc.running) return
    root.lastError = ""
    cmdProc.command = zoradCmd(args)
    cmdProc.running = true
  }

  function togglePause() {
    if (!root.zoraRunning || !root.pauseEnabled) return
    runZorad(root.isPaused ? ["resume"] : ["pause"])
  }

  function pauseOneHour() {
    if (!root.zoraRunning || !root.pauseEnabled) return
    runZorad(["pause", "1h"])
  }

  function toggleSpeak() {
    if (!root.zoraRunning || !root.speechAvailable || root.speakPending || speakProc.running) return
    root.lastError = ""
    root.speakPending = true
    var next = !root.speakReplies
    speakProc.command = zoradCmd(["settings", "set", JSON.stringify({ speakReplies: next })])
    speakProc.running = true
  }

  function restartService() {
    if (restartProc.running) return
    root.lastError = ""
    restartProc.running = true
  }

  Commons.Translations {
    id: strings
    directory: Qt.resolvedUrl("i18n")
  }

  // Live refresh only while the popup is open (zero polling when closed).
  Timer {
    id: liveHistoryTimer
    interval: 2000
    repeat: true
    running: root.popupOpen
    onTriggered: root.refreshHistory()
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
        try {
          var data = JSON.parse(text)
          if (data && Array.isArray(data.problems) && data.problems.length > 0) {
            root.speakPending = false
            root.lastError = "Saved, but not applied: " + data.problems.join("; ")
          }
        } catch (e) {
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
    tooltipText: root.statusTooltip !== ""
      ? root.plainText(root.statusTooltip)
      : strings.t("title") + ": " + root.localizedStatus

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
    contentWidth: popup.fittedContentWidth(Style.space(340))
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

      // Tab bar: Responses / Transcript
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
        height: Math.min(Style.space(220), Math.max(Style.space(36), historyContent.implicitHeight))
        contentWidth: width
        contentHeight: historyContent.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        Column {
          id: historyContent
          width: historyFlick.width
          spacing: Style.space(8)

          // Responses view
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
            delegate: Column {
              required property var modelData
              width: historyContent.width
              spacing: Style.space(2)

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: {
                  var parts = []
                  if (modelData.time !== "") parts.push(modelData.time)
                  if (modelData.harness !== "") parts.push(modelData.harness)
                  var statusLabel = modelData.status === "succeeded" ? strings.t("exec.done")
                    : (modelData.status === "running" ? strings.t("exec.running")
                    : (modelData.status === "queued" ? strings.t("exec.queued")
                    : (modelData.status === "failed" ? strings.t("exec.failed") : modelData.status)))
                  if (statusLabel !== "") parts.push(statusLabel)
                  return parts.join(" · ")
                }
                color: modelData.status === "failed" ? Commons.Color.urgent
                  : ((modelData.status === "running" || modelData.status === "queued") ? Commons.Color.accent : Commons.Color.muted)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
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
                visible: modelData.summary !== ""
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

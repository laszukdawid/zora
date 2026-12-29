import QtQuick
import Quickshell.Io
import "Model.js" as Model

// Runs a child process with incremental stdout/stderr size caps and an
// independent wall-clock deadline so oversized output or a stalled backend
// cannot exhaust shell memory or block later refreshes.
Item {
  id: root

  property int maxStdoutChars: 65536
  property int maxStderrChars: Model.MAX_STDERR_CHARS
  property bool abortOnStdoutOverflow: true
  property int timeoutMs: 10000
  readonly property bool running: !root._settled

  property string _stdout: ""
  property string _stderr: ""
  property string _abortReason: ""
  property bool _started: false
  property bool _settled: true

  signal completed(bool ok, int exitCode, string stdoutText, string stderrText, string failureReason)

  function start(argv, overrideTimeoutMs) {
    if (root.running) return false
    root._stdout = ""
    root._stderr = ""
    root._abortReason = ""
    root._started = false
    root._settled = false

    var deadline = (overrideTimeoutMs !== undefined && overrideTimeoutMs > 0)
      ? overrideTimeoutMs
      : root.timeoutMs
    if (deadline > 0) {
      deadlineTimer.interval = deadline
      deadlineTimer.restart()
    } else {
      deadlineTimer.stop()
    }

    proc.command = argv
    proc.running = true
    return true
  }

  function abort(reason) {
    if (root._settled || root._abortReason !== "") return
    root._abortReason = reason || "cancelled"
    root._stdout = ""
    root._stderr = ""
    deadlineTimer.stop()
    if (proc.running) {
      proc.signal(9)
    } else {
      root._settle(false, -1, "", "", root._abortReason)
    }
  }

  function _settle(ok, exitCode, outText, errText, failureReason) {
    if (root._settled) return
    root._settled = true
    deadlineTimer.stop()
    root._stdout = ""
    root._stderr = ""
    root._abortReason = ""
    root.completed(ok, exitCode, outText, errText, failureReason)
  }

  Component.onDestruction: {
    deadlineTimer.stop()
    if (proc.running) proc.signal(15)
  }

  Timer {
    id: deadlineTimer
    repeat: false
    onTriggered: root.abort("timeout")
  }

  Process {
    id: proc
    running: false
    onStarted: root._started = true
    onRunningChanged: {
      if (!running && !root._started && !root._settled) {
        root._settle(false, -1, "", "", root._abortReason || "startFailed")
      }
    }
    stdout: SplitParser {
      splitMarker: ""
      onRead: function(chunk) {
        if (root._settled || root._abortReason !== "") return
        if (root.abortOnStdoutOverflow) {
          var res = Model.appendBounded(root._stdout, chunk, root.maxStdoutChars)
          if (res.exceeded) {
            root.abort("tooLarge")
            return
          }
          root._stdout = res.text
        } else {
          root._stdout = Model.appendTruncated(root._stdout, chunk, root.maxStdoutChars)
        }
      }
    }
    stderr: SplitParser {
      splitMarker: ""
      onRead: function(chunk) {
        if (root._settled || root._abortReason !== "") return
        root._stderr = Model.appendTruncated(root._stderr, chunk, root.maxStderrChars)
      }
    }
    onExited: function(exitCode, exitStatus) {
      var out = root._stdout
      var err = root._stderr
      var reason = root._abortReason
      var ok = reason === "" && exitStatus === 0 && exitCode === 0
      root._settle(ok, exitCode, reason === "" ? out : "", reason === "" ? err : "", reason)
    }
  }
}

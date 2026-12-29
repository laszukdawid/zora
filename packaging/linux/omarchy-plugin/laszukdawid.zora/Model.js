var MAX_STATUS_BYTES = 65536
var MAX_COMMANDS_BYTES = 524288
var MAX_TRANSCRIPT_BYTES = 262144
var MAX_HELP_BYTES = 65536
var MAX_SETTINGS_BYTES = 65536
var MAX_RESOLVE_BYTES = 8192
var MAX_VOICE_LINE_CHARS = 4096
var MAX_VOICE_STDOUT_CHARS = 1048576
var MAX_STDERR_CHARS = 1024
var MAX_COMMANDS = 10
var MAX_TRANSCRIPT = 15
var MAX_TEXT_LEN = 240

function appendBounded(current, chunk, maxChars) {
  var base = String(current || "")
  var piece = String(chunk || "")
  var limit = maxChars > 0 ? maxChars : MAX_STATUS_BYTES
  if (base.length + piece.length > limit) {
    return { text: "", exceeded: true }
  }
  return { text: base + piece, exceeded: false }
}

function appendTruncated(current, chunk, maxChars) {
  var base = String(current || "")
  var limit = maxChars > 0 ? maxChars : MAX_STDERR_CHARS
  if (base.length >= limit) return base
  var piece = String(chunk || "")
  if (piece.length === 0) return base
  var remaining = limit - base.length
  return base + (piece.length > remaining ? piece.slice(0, remaining) : piece)
}

function consumeBoundedLines(buffer, chunk, maxLineChars) {
  var limit = maxLineChars > 0 ? maxLineChars : MAX_VOICE_LINE_CHARS
  var buf = String(buffer === undefined || buffer === null ? "" : buffer)
  if (buf.length > limit) {
    return { ok: false, lines: [], buffer: "" }
  }
  var s = String(chunk === undefined || chunk === null ? "" : chunk)
  var lines = []
  var pos = 0
  while (pos < s.length) {
    var nl = s.indexOf("\n", pos)
    if (nl === -1) {
      var remLen = s.length - pos
      if (buf.length + remLen > limit) {
        return { ok: false, lines: [], buffer: "" }
      }
      buf += s.slice(pos)
      break
    }
    var partLen = nl - pos
    if (buf.length + partLen > limit) {
      return { ok: false, lines: [], buffer: "" }
    }
    lines.push(buf + s.slice(pos, nl))
    buf = ""
    pos = nl + 1
  }
  return { ok: true, lines: lines, buffer: buf }
}

function buildStatusReadCommand(statusPath) {
  var path = String(statusPath === undefined || statusPath === null ? "" : statusPath).trim()
  if (path.length === 0) return []
  return ["head", "-c", String(MAX_STATUS_BYTES + 1), "--", path]
}

var ALLOWED_STATES = {
  idle: true,
  paused: true,
  listening: true,
  running: true,
  done: true,
  failed: true,
  degraded: true,
  stopped: true
}

var ALLOWED_SPEAKERS = {
  me: true,
  them: true,
  mixed: true,
  unknown: true
}

var ALLOWED_VOICE_COMMANDS = {
  anyone: true,
  owner: true
}

var ALLOWED_VOICE_PHASES = {
  downloading: true,
  recording: true,
  calibrating: true,
  done: true,
  error: true
}

var ACTIVE_JOB_STATUSES = {
  queued: true,
  starting: true,
  running: true
}

function hasOwn(obj, key) {
  return Object.prototype.hasOwnProperty.call(obj, key)
}

function clampNumber(value, minVal, maxVal, fallback) {
  var n = Number(value)
  if (!isFinite(n)) return fallback
  if (n < minVal) return minVal
  if (n > maxVal) return maxVal
  return n
}

function roundTwo(value) {
  return Math.round(value * 100) / 100
}

function validJobId(id) {
  return /^[A-Za-z0-9_-]{1,80}$/.test(String(id === undefined || id === null ? "" : id))
}

function isFullJobId(id) {
  return /^(?:(?:desk|turn)-)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(
    String(id === undefined || id === null ? "" : id)
  )
}

// IPC callers do not have access to the full database (only the 10 newest
// executions are cached in the popup), so require a full canonical job ID
// rather than expanding a short prefix against a bounded cache.
function validateIpcJobId(input) {
  var id = String(input === undefined || input === null ? "" : input).trim()
  if (!isFullJobId(id)) return { ok: false, reason: "invalid", id: "" }
  return { ok: true, reason: "ok", id: id }
}

function isActiveStatus(status) {
  return hasOwn(ACTIVE_JOB_STATUSES, String(status || "")) && ACTIVE_JOB_STATUSES[String(status || "")] === true
}

function isCancelledExecution(item) {
  if (!item || typeof item !== "object") return false
  return item.status === "failed" && String(item.summary || "").trim().toLowerCase() === "cancelled"
}

function canStopExecution(item, allowQueued) {
  if (!item || typeof item !== "object" || !validJobId(item.id)) return false
  if (!isActiveStatus(item.status)) return false
  if (item.status === "queued" && allowQueued === false) return false
  return true
}

function canInspectExecution(item, supportsTrace) {
  if (supportsTrace === false) return false
  return Boolean(item && typeof item === "object" && validJobId(item.id))
}

function parseZoradHelpCapabilities(raw) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_HELP_BYTES) {
    return { known: false, trace: false, queuedCancel: false, voice: false }
  }
  var hasTrace = /\bjobs\b[^\n]*\btrace\b/.test(raw)
  var hasQueuedCancel = hasTrace || /cancel a running or queued/i.test(raw)
  var hasVoice = /\bvoice\b[^\n]*\benroll\b/.test(raw)
  return { known: true, trace: hasTrace, queuedCancel: hasQueuedCancel, voice: hasVoice }
}

function resolveLocalPath(rawPath, homeDir, baseDir, treatBareAsRelative) {
  var p = String(rawPath === undefined || rawPath === null ? "" : rawPath).trim()
  if (p.length === 0) return ""
  var home = String(homeDir || "").replace(/\/+$/, "")
  var base = String(baseDir || home || "").replace(/\/+$/, "")
  if (p === "~") return home || p
  if (p.indexOf("~/") === 0) return home ? (home + p.slice(1)) : p
  if (p.charAt(0) === "/") return p
  if (p.indexOf("/") >= 0 || treatBareAsRelative === true) {
    var rel = p.replace(/^\.\//, "")
    return base ? (base + "/" + rel) : p
  }
  return p
}

function clampString(value, maxLen) {
  var limit = maxLen > 0 ? maxLen : MAX_TEXT_LEN
  var text = String(value === undefined || value === null ? "" : value)
  if (text.length <= limit) return text
  return text.slice(0, Math.max(0, limit - 1)) + "…"
}

// Neutralize markup before passing dynamic text to Omarchy-owned sinks
// (such as bar tooltips) whose Text.AutoText or rich-text interpretation
// the plugin cannot disable directly.
function plainText(value, maxLen) {
  var safe = clampString(value, maxLen)
  return safe
    .replace(/[\r\n\t]+/g, " ")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .trim()
}

function defaultStatus() {
  return {
    ok: false,
    icon: "stopped",
    running: false,
    paused: false,
    stateLine: "",
    tooltip: "",
    pauseEnabled: false,
    showPauseHour: false,
    speakReplies: false,
    speechKnown: false,
    speechAvailable: true,
    activeStep: "",
    voiceKnown: false,
    voiceCommands: "anyone",
    voiceThreshold: 0.5,
    voiceBlockWhilePlaying: true,
    voiceEnrolled: false,
    voiceEnrolledSeconds: 0
  }
}

function parseStatus(raw) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_STATUS_BYTES) {
    return defaultStatus()
  }
  try {
    var data = JSON.parse(raw)
    if (!data || typeof data !== "object" || Array.isArray(data)) {
      return defaultStatus()
    }
    var rawIcon = String(data.icon || "stopped")
    var icon = (hasOwn(ALLOWED_STATES, rawIcon) && ALLOWED_STATES[rawIcon] === true) ? rawIcon : "stopped"
    var hasSpeak = typeof data.speakReplies === "boolean"
    var rawVoiceCmd = typeof data.voiceCommands === "string" ? data.voiceCommands.trim() : ""
    var hasVoice = hasOwn(ALLOWED_VOICE_COMMANDS, rawVoiceCmd) || typeof data.voiceEnrolled === "boolean"
    var voiceCommands = hasOwn(ALLOWED_VOICE_COMMANDS, rawVoiceCmd) ? rawVoiceCmd : "anyone"
    var voiceThreshold = roundTwo(clampNumber(data.voiceThreshold, 0.05, 0.95, 0.5))
    var voiceBlockWhilePlaying = typeof data.voiceBlockWhilePlaying === "boolean" ? data.voiceBlockWhilePlaying : true
    var voiceEnrolled = data.voiceEnrolled === true
    var voiceEnrolledSeconds = voiceEnrolled ? clampNumber(data.voiceEnrolledSeconds, 0, 3600, 0) : 0
    return {
      ok: true,
      icon: icon,
      running: data.running === true,
      paused: typeof data.paused === "boolean" ? data.paused : (icon === "paused"),
      stateLine: clampString(data.stateLine || "", 160),
      tooltip: clampString(data.tooltip || "", 240),
      pauseEnabled: data.pauseEnabled === true,
      showPauseHour: data.showPauseHour === true,
      speakReplies: hasSpeak ? data.speakReplies : false,
      speechKnown: hasSpeak,
      speechAvailable: data.speechAvailable !== false,
      activeStep: typeof data.activeStep === "string" ? clampString(data.activeStep, 120) : "",
      voiceKnown: hasVoice,
      voiceCommands: voiceCommands,
      voiceThreshold: voiceThreshold,
      voiceBlockWhilePlaying: voiceBlockWhilePlaying,
      voiceEnrolled: voiceEnrolled,
      voiceEnrolledSeconds: voiceEnrolledSeconds
    }
  } catch (e) {
    return defaultStatus()
  }
}

function parseVoiceProgress(rawLine) {
  if (typeof rawLine !== "string") return { ok: false }
  var line = rawLine.trim()
  if (line.length === 0 || line.length > MAX_VOICE_LINE_CHARS) return { ok: false }
  try {
    var data = JSON.parse(line)
    if (!data || typeof data !== "object" || Array.isArray(data)) return { ok: false }
    var phase = typeof data.phase === "string" ? data.phase.trim() : ""
    if (!hasOwn(ALLOWED_VOICE_PHASES, phase)) return { ok: false }
    var rawCmd = typeof data.commands === "string" ? data.commands.trim() : ""
    return {
      ok: true,
      phase: phase,
      message: clampString(data.message || "", 160),
      error: clampString(data.error || "", 200),
      elapsed: clampNumber(data.elapsed, 0, 600, 0),
      maxSeconds: clampNumber(data.maxSeconds, 1, 600, 45),
      speechSeconds: clampNumber(data.speechSeconds, 0, 600, 0),
      minSpeechSeconds: clampNumber(data.minSpeechSeconds, 1, 600, 15),
      targetSpeechSeconds: clampNumber(data.targetSpeechSeconds, 1, 600, 25),
      level: clampNumber(data.level, 0, 1, 0),
      canFinish: data.canFinish === true,
      seconds: clampNumber(data.seconds, 0, 3600, 0),
      threshold: roundTwo(clampNumber(data.threshold, 0.05, 0.95, 0.5)),
      scoreMin: roundTwo(clampNumber(data.scoreMin, -1, 1, 0)),
      scoreMedian: roundTwo(clampNumber(data.scoreMedian, -1, 1, 0)),
      scoreMax: roundTwo(clampNumber(data.scoreMax, -1, 1, 0)),
      commands: hasOwn(ALLOWED_VOICE_COMMANDS, rawCmd) ? rawCmd : "anyone"
    }
  } catch (e) {
    return { ok: false }
  }
}

function parseCommands(raw, formatTimeFn) {
  var empty = {
    ok: false,
    items: [],
    activeIds: {},
    capabilities: { known: false, trace: false, queuedCancel: false }
  }
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_COMMANDS_BYTES) {
    return empty
  }
  var fmt = typeof formatTimeFn === "function" ? formatTimeFn : function() { return "" }
  try {
    var data = JSON.parse(raw)
    var list = Array.isArray(data && data.commands) ? data.commands : []
    var caps = data && data.capabilities && typeof data.capabilities === "object" && !Array.isArray(data.capabilities)
      ? {
          known: true,
          trace: data.capabilities.trace === true,
          queuedCancel: data.capabilities.queuedCancel === true
        }
      : { known: false, trace: false, queuedCancel: false }
    var activeIds = Object.create(null)
    var activeCount = 0
    for (var j = 0; j < list.length; j++) {
      var row = list[j]
      if (!row || typeof row !== "object") continue
      var rowStatus = clampString(row.status || "", 24)
      var rowId = clampString(String(row.id || "").trim(), 80)
      if (isActiveStatus(rowStatus) && validJobId(rowId) && activeCount < 1024) {
        if (!activeIds[rowId]) activeCount++
        activeIds[rowId] = true
      }
    }
    var out = []
    var start = Math.max(0, list.length - MAX_COMMANDS)
    for (var i = list.length - 1; i >= start; i--) {
      var c = list[i]
      if (!c || typeof c !== "object") continue
      var id = clampString(String(c.id || "").trim(), 80)
      var summary = clampString(String(c.summary || c.error || "").trim(), 320)
      out.push({
        id: validJobId(id) ? id : "",
        time: clampString(fmt(c.finished_at || c.captured_at), 16),
        harness: clampString(c.harness || "", 24),
        prompt: clampString(String(c.text || "").trim(), 120),
        status: clampString(c.status || "", 24),
        summary: summary,
        sessionId: clampString(String(c.session_id || "").trim(), 80),
        workspace: clampString(String(c.workspace || "").trim(), 240)
      })
    }
    return { ok: true, items: out, activeIds: activeIds, capabilities: caps }
  } catch (e) {
    return empty
  }
}

// Keep a stop tracked while its CLI request is still queued/running or while the full
// `commands --json` payload still reports the job as active (even if outside the 10-row view).
function reconcileStoppingJobs(stoppingJobs, activeIds, activeCancelId, pendingCancels) {
  var next = {}
  var changed = false
  var active = activeIds && typeof activeIds === "object" ? activeIds : {}
  var pending = Array.isArray(pendingCancels) ? pendingCancels : []
  var src = stoppingJobs && typeof stoppingJobs === "object" ? stoppingJobs : {}
  for (var key in src) {
    if (!src[key]) continue
    var inFlight = key === activeCancelId || pending.indexOf(key) >= 0
    if (inFlight || (hasOwn(active, key) && active[key] === true)) {
      next[key] = src[key]
    } else {
      changed = true
    }
  }
  return { next: next, changed: changed }
}

function parseTranscript(raw, formatTimeFn) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_TRANSCRIPT_BYTES) {
    return { ok: false, items: [] }
  }
  var fmt = typeof formatTimeFn === "function" ? formatTimeFn : function() { return "" }
  try {
    var data = JSON.parse(raw)
    var segs = Array.isArray(data && data.segments) ? data.segments : []
    var out = []
    for (var i = segs.length - 1; i >= 0 && out.length < MAX_TRANSCRIPT; i--) {
      var s = segs[i]
      if (!s || typeof s !== "object") continue
      var text = clampString(String(s.text || "").trim(), 200)
      if (text.length === 0) continue
      var rawSpeaker = typeof s.speaker === "string" ? s.speaker.trim().toLowerCase() : "unknown"
      var speaker = hasOwn(ALLOWED_SPEAKERS, rawSpeaker) ? rawSpeaker : "unknown"
      out.push({
        time: clampString(fmt(s.start), 16),
        text: text,
        speaker: speaker
      })
    }
    return { ok: true, items: out }
  } catch (e) {
    return { ok: false, items: [] }
  }
}

function parseSettingsProblems(raw) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_SETTINGS_BYTES) {
    return []
  }
  try {
    var data = JSON.parse(raw)
    if (!data || !Array.isArray(data.problems)) return []
    var out = []
    for (var i = 0; i < data.problems.length && out.length < 10; i++) {
      var msg = clampString(String(data.problems[i] || "").trim(), 160)
      if (msg.length > 0) out.push(msg)
    }
    return out
  } catch (e) {
    return []
  }
}

function buildZoradCommand(zoradBin, zoradConfig, args) {
  var cmd = [String(zoradBin || "").trim()]
  var cfg = String(zoradConfig || "").trim()
  if (cfg.length > 0) {
    cmd.push("--config", cfg)
  }
  if (Array.isArray(args)) {
    for (var i = 0; i < args.length; i++) {
      cmd.push(String(args[i]))
    }
  }
  return cmd
}

function buildCancelJobCommand(zoradBin, zoradConfig, jobId) {
  if (!validJobId(jobId)) return []
  return buildZoradCommand(zoradBin, zoradConfig, ["jobs", "cancel", String(jobId)])
}

function buildTraceLaunchCommand(zoradBin, zoradConfig, jobId, homeDir, baseDir) {
  if (!validJobId(jobId)) return []
  var bin = resolveLocalPath(zoradBin, homeDir, baseDir, false)
  if (bin.length === 0) return []
  var cfg = resolveLocalPath(zoradConfig, homeDir, baseDir, true)
  var zorad = buildZoradCommand(bin, cfg, ["jobs", "trace", String(jobId), "--wait"])
  if (zorad.length === 0 || zorad[0].length === 0) return []
  return ["omarchy-launch-terminal", "--app-id=org.omarchy.zora-trace", "-e"].concat(zorad)
}

function buildVoiceEnrollCommand(zoradBin, zoradConfig, enableOwnerOnly) {
  var bin = String(zoradBin || "").trim()
  if (bin.length === 0) return []
  var args = ["voice", "enroll", "--json", "--seconds", "45", "--target-speech", "25"]
  if (enableOwnerOnly) {
    args.push("--owner-only")
  } else {
    args.push("--no-prompt")
  }
  return buildZoradCommand(bin, zoradConfig, args)
}

function buildVoiceForgetCommand(zoradBin, zoradConfig) {
  var bin = String(zoradBin || "").trim()
  if (bin.length === 0) return []
  return buildZoradCommand(bin, zoradConfig, ["voice", "forget", "--reset-mode"])
}

function buildVoiceSettingsCommand(zoradBin, zoradConfig, voicePatch) {
  var bin = String(zoradBin || "").trim()
  if (bin.length === 0 || !voicePatch || typeof voicePatch !== "object") return []
  var clean = {}
  if (typeof voicePatch.commands === "string" && hasOwn(ALLOWED_VOICE_COMMANDS, voicePatch.commands)) {
    clean.commands = voicePatch.commands
  }
  if (voicePatch.threshold !== undefined && voicePatch.threshold !== null) {
    var th = Number(voicePatch.threshold)
    if (!isFinite(th) || th < 0.05 || th > 0.95) return []
    clean.threshold = roundTwo(th)
  }
  if (typeof voicePatch.blockWhilePlaying === "boolean") {
    clean.blockWhilePlaying = voicePatch.blockWhilePlaying
  }
  if (Object.keys(clean).length === 0) return []
  return buildZoradCommand(bin, zoradConfig, ["settings", "set", JSON.stringify({ voice: clean })])
}

function tooltipText(statusTooltip, title, localizedStatus) {
  var dynamicTip = String(statusTooltip || "").trim()
  if (dynamicTip.length > 0) {
    return plainText(dynamicTip, 240)
  }
  return plainText(String(title || "Zora") + ": " + String(localizedStatus || ""), 240)
}

function formatExecutionMeta(item, statusLabel) {
  if (!item || typeof item !== "object") return ""
  var parts = []
  if (item.time) parts.push(String(item.time))
  if (item.harness) parts.push(String(item.harness))
  if (statusLabel) parts.push(String(statusLabel))
  return parts.join(" · ")
}

if (typeof module !== "undefined") {
  module.exports = {
    MAX_STATUS_BYTES: MAX_STATUS_BYTES,
    MAX_COMMANDS_BYTES: MAX_COMMANDS_BYTES,
    MAX_TRANSCRIPT_BYTES: MAX_TRANSCRIPT_BYTES,
    MAX_HELP_BYTES: MAX_HELP_BYTES,
    MAX_SETTINGS_BYTES: MAX_SETTINGS_BYTES,
    MAX_RESOLVE_BYTES: MAX_RESOLVE_BYTES,
    MAX_VOICE_LINE_CHARS: MAX_VOICE_LINE_CHARS,
    MAX_VOICE_STDOUT_CHARS: MAX_VOICE_STDOUT_CHARS,
    MAX_STDERR_CHARS: MAX_STDERR_CHARS,
    appendBounded: appendBounded,
    appendTruncated: appendTruncated,
    consumeBoundedLines: consumeBoundedLines,
    buildStatusReadCommand: buildStatusReadCommand,
    ALLOWED_STATES: ALLOWED_STATES,
    ALLOWED_SPEAKERS: ALLOWED_SPEAKERS,
    ALLOWED_VOICE_COMMANDS: ALLOWED_VOICE_COMMANDS,
    ALLOWED_VOICE_PHASES: ALLOWED_VOICE_PHASES,
    ACTIVE_JOB_STATUSES: ACTIVE_JOB_STATUSES,
    validJobId: validJobId,
    isFullJobId: isFullJobId,
    validateIpcJobId: validateIpcJobId,
    isActiveStatus: isActiveStatus,
    isCancelledExecution: isCancelledExecution,
    canStopExecution: canStopExecution,
    canInspectExecution: canInspectExecution,
    parseZoradHelpCapabilities: parseZoradHelpCapabilities,
    resolveLocalPath: resolveLocalPath,
    clampString: clampString,
    plainText: plainText,
    defaultStatus: defaultStatus,
    parseStatus: parseStatus,
    parseVoiceProgress: parseVoiceProgress,
    parseCommands: parseCommands,
    reconcileStoppingJobs: reconcileStoppingJobs,
    parseTranscript: parseTranscript,
    parseSettingsProblems: parseSettingsProblems,
    buildZoradCommand: buildZoradCommand,
    buildCancelJobCommand: buildCancelJobCommand,
    buildTraceLaunchCommand: buildTraceLaunchCommand,
    buildVoiceEnrollCommand: buildVoiceEnrollCommand,
    buildVoiceForgetCommand: buildVoiceForgetCommand,
    buildVoiceSettingsCommand: buildVoiceSettingsCommand,
    tooltipText: tooltipText,
    formatExecutionMeta: formatExecutionMeta
  }
}

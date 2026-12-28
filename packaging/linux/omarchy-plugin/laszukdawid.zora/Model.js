var MAX_STATUS_BYTES = 65536
var MAX_COMMANDS_BYTES = 524288
var MAX_TRANSCRIPT_BYTES = 262144
var MAX_COMMANDS = 10
var MAX_TRANSCRIPT = 15
var MAX_TEXT_LEN = 240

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
    activeStep: ""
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
    var icon = ALLOWED_STATES[rawIcon] ? rawIcon : "stopped"
    var hasSpeak = typeof data.speakReplies === "boolean"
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
      activeStep: typeof data.activeStep === "string" ? clampString(data.activeStep, 120) : ""
    }
  } catch (e) {
    return defaultStatus()
  }
}

function parseCommands(raw, formatTimeFn) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_COMMANDS_BYTES) {
    return { ok: false, items: [] }
  }
  var fmt = typeof formatTimeFn === "function" ? formatTimeFn : function() { return "" }
  try {
    var data = JSON.parse(raw)
    var list = Array.isArray(data && data.commands) ? data.commands : []
    var out = []
    var start = Math.max(0, list.length - MAX_COMMANDS)
    for (var i = list.length - 1; i >= start; i--) {
      var c = list[i]
      if (!c || typeof c !== "object") continue
      out.push({
        time: clampString(fmt(c.finished_at || c.captured_at), 16),
        harness: clampString(c.harness || "", 24),
        prompt: clampString(String(c.text || "").trim(), 120),
        status: clampString(c.status || "", 24),
        summary: clampString(String(c.summary || c.error || "").trim(), 320)
      })
    }
    return { ok: true, items: out }
  } catch (e) {
    return { ok: false, items: [] }
  }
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
      out.push({
        time: clampString(fmt(s.start), 16),
        text: text
      })
    }
    return { ok: true, items: out }
  } catch (e) {
    return { ok: false, items: [] }
  }
}

function parseSettingsProblems(raw) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_STATUS_BYTES) {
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
    ALLOWED_STATES: ALLOWED_STATES,
    clampString: clampString,
    plainText: plainText,
    defaultStatus: defaultStatus,
    parseStatus: parseStatus,
    parseCommands: parseCommands,
    parseTranscript: parseTranscript,
    parseSettingsProblems: parseSettingsProblems,
    buildZoradCommand: buildZoradCommand,
    tooltipText: tooltipText,
    formatExecutionMeta: formatExecutionMeta
  }
}

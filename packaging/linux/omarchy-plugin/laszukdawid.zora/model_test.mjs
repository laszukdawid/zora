import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const Model = require("./Model.js");

test("plainText neutralizes markup-shaped input and clamps length", () => {
  const payload = '<img src="https://example.invalid/tracker"> & <b>zora</b>\nnext';
  const safe = Model.plainText(payload);
  assert.equal(
    safe,
    '&lt;img src="https://example.invalid/tracker"&gt; &amp; &lt;b&gt;zora&lt;/b&gt; next'
  );
  assert.ok(!safe.includes("<"));
  assert.ok(!safe.includes(">"));

  const clamped = Model.plainText("a".repeat(300), 60);
  assert.equal(clamped.length, 60);
  assert.ok(clamped.endsWith("…"));
});

test("tooltipText escapes dynamic status tooltip and fallback text", () => {
  const dynamic = Model.tooltipText(
    'Zora: <a href="https://evil.invalid">running</a> & listening',
    "Zora",
    "Idle"
  );
  assert.ok(!dynamic.includes("<a"));
  assert.ok(
    dynamic.includes('&lt;a href="https://evil.invalid"&gt;running&lt;/a&gt; &amp; listening')
  );

  const fallback = Model.tooltipText("", "Zora", "Paused <test>");
  assert.equal(fallback, "Zora: Paused &lt;test&gt;");
});

test("parseStatus validates icon allowlist, clamps fields, and rejects bad payloads", () => {
  const raw = JSON.stringify({
    running: true,
    paused: false,
    icon: "running",
    stateLine: "Running command on pi",
    tooltip: "Zora: running command",
    pauseEnabled: true,
    showPauseHour: true,
    speakReplies: true,
    speechAvailable: true,
    activeStep: "Editing src/main.rs",
  });

  const parsed = Model.parseStatus(raw);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.icon, "running");
  assert.equal(parsed.running, true);
  assert.equal(parsed.paused, false);
  assert.equal(parsed.speakReplies, true);
  assert.equal(parsed.speechKnown, true);
  assert.equal(parsed.speechAvailable, true);
  assert.equal(parsed.activeStep, "Editing src/main.rs");

  const unknownIcon = Model.parseStatus(JSON.stringify({ icon: "bogus", running: true }));
  assert.equal(unknownIcon.ok, true);
  assert.equal(unknownIcon.icon, "stopped");
  assert.equal(unknownIcon.speechKnown, false);

  assert.equal(Model.parseStatus("{not-json").ok, false);
  assert.equal(Model.parseStatus("[]").ok, false);
  assert.equal(Model.parseStatus("x".repeat(70000)).ok, false);
});

test("parseCommands returns newest 10 entries in reverse order, validates ids, and clamps strings", () => {
  const commands = [];
  for (let i = 1; i <= 14; i++) {
    commands.push({
      id: `job-${i}`,
      captured_at: 1700000000 + i * 60,
      finished_at: 1700000010 + i * 60,
      harness: "pi",
      text: `command ${i} ${"x".repeat(200)}`,
      status: i === 14 ? "running" : "succeeded",
      summary: `summary ${i}`,
      session_id: `sess-${i}`,
      workspace: `/home/u/ws-${i}`,
    });
  }
  commands.push({
    id: "../evil;rm -rf /",
    captured_at: 1700009999,
    harness: "pi",
    text: "bad id command",
    status: "running",
    summary: "",
  });

  const parsed = Model.parseCommands(JSON.stringify({ commands }), (ts) => `t:${ts}`);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.items.length, 10);
  assert.equal(parsed.items[0].id, "");
  assert.equal(Model.canStopExecution(parsed.items[0]), false);
  assert.equal(Model.canInspectExecution(parsed.items[0]), false);

  assert.equal(parsed.items[1].id, "job-14");
  assert.equal(parsed.items[1].sessionId, "sess-14");
  assert.equal(parsed.items[1].workspace, "/home/u/ws-14");
  assert.equal(Model.canStopExecution(parsed.items[1]), true);
  assert.equal(Model.canInspectExecution(parsed.items[1]), true);
  assert.ok(parsed.items[1].prompt.startsWith("command 14 "));
  assert.equal(parsed.items[1].prompt.length, 120);
  assert.equal(parsed.items[1].time, `t:${1700000010 + 14 * 60}`);

  assert.equal(parsed.items[2].id, "job-13");
  assert.equal(Model.canStopExecution(parsed.items[2]), false);
  assert.equal(Model.canInspectExecution(parsed.items[2]), true);

  assert.equal(Model.parseCommands("{bad").ok, false);
});

test("parseTranscript returns newest 15 non-empty segments", () => {
  const segments = [];
  for (let i = 1; i <= 20; i++) {
    segments.push({ start: 1000 + i, text: i % 5 === 0 ? "   " : `line ${i}` });
  }

  const parsed = Model.parseTranscript(JSON.stringify({ segments }), (ts) => `${ts}`);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.items.length, 15);
  assert.equal(parsed.items[0].text, "line 19");
  assert.equal(parsed.items[0].time, "1019");
  assert.ok(parsed.items.every((item) => item.text.trim().length > 0));
});

test("buildZoradCommand constructs safe argv arrays with optional config", () => {
  assert.deepEqual(
    Model.buildZoradCommand("/home/u/.local/bin/zorad", "", ["pause", "1h"]),
    ["/home/u/.local/bin/zorad", "pause", "1h"]
  );
  assert.deepEqual(
    Model.buildZoradCommand("/usr/local/bin/zorad", "/etc/zora/config.yaml", ["resume"]),
    ["/usr/local/bin/zorad", "--config", "/etc/zora/config.yaml", "resume"]
  );
});

test("parseSettingsProblems extracts bounded problem strings", () => {
  const problems = Model.parseSettingsProblems(
    JSON.stringify({ problems: ["missing workspace", "", "bad harness"] })
  );
  assert.deepEqual(problems, ["missing workspace", "bad harness"]);
  assert.deepEqual(Model.parseSettingsProblems("{invalid"), []);
});

test("formatExecutionMeta joins non-empty metadata fields", () => {
  assert.equal(
    Model.formatExecutionMeta({ time: "14:20", harness: "pi" }, "done"),
    "14:20 · pi · done"
  );
  assert.equal(
    Model.formatExecutionMeta({ time: "", harness: "claude" }, "running"),
    "claude · running"
  );
});

test("execution action helpers validate job ids and build safe argv arrays", () => {
  assert.equal(Model.validJobId("3a609568-b6b8-4556-87ec-9496a38d78f4"), true);
  assert.equal(Model.validJobId("desk-1234_abcd"), true);
  assert.equal(Model.validJobId(""), false);
  assert.equal(Model.validJobId("../escape"), false);
  assert.equal(Model.validJobId("id with spaces"), false);
  assert.equal(Model.validJobId("id;whoami"), false);

  assert.equal(Model.isActiveStatus("running"), true);
  assert.equal(Model.isActiveStatus("starting"), true);
  assert.equal(Model.isActiveStatus("queued"), true);
  assert.equal(Model.isActiveStatus("succeeded"), false);
  assert.equal(Model.isActiveStatus("failed"), false);
  assert.equal(Model.isActiveStatus("ambiguous"), false);

  assert.equal(
    Model.isCancelledExecution({ status: "failed", summary: "cancelled" }),
    true
  );
  assert.equal(
    Model.isCancelledExecution({ status: "failed", summary: "exit 1: boom" }),
    false
  );

  assert.deepEqual(
    Model.buildCancelJobCommand("/home/u/.local/bin/zorad", "", "3a609568-b6b8"),
    ["/home/u/.local/bin/zorad", "jobs", "cancel", "3a609568-b6b8"]
  );
  assert.deepEqual(
    Model.buildCancelJobCommand("/home/u/.local/bin/zorad", "/etc/zora.yaml", "3a609568-b6b8"),
    ["/home/u/.local/bin/zorad", "--config", "/etc/zora.yaml", "jobs", "cancel", "3a609568-b6b8"]
  );
  assert.deepEqual(
    Model.buildCancelJobCommand("/home/u/.local/bin/zorad", "", "$(evil)"),
    []
  );

  assert.deepEqual(
    Model.buildTraceLaunchCommand("/home/u/.local/bin/zorad", "", "3a609568-b6b8"),
    [
      "omarchy-launch-terminal",
      "--app-id=org.omarchy.zora-trace",
      "-e",
      "/home/u/.local/bin/zorad",
      "jobs",
      "trace",
      "3a609568-b6b8",
      "--wait",
    ]
  );
  assert.deepEqual(
    Model.buildTraceLaunchCommand("/home/u/.local/bin/zorad", "/etc/zora.yaml", "3a609568-b6b8"),
    [
      "omarchy-launch-terminal",
      "--app-id=org.omarchy.zora-trace",
      "-e",
      "/home/u/.local/bin/zorad",
      "--config",
      "/etc/zora.yaml",
      "jobs",
      "trace",
      "3a609568-b6b8",
      "--wait",
    ]
  );
  assert.deepEqual(
    Model.buildTraceLaunchCommand("/home/u/.local/bin/zorad", "", "../bad"),
    []
  );

  // Relative zorad/config paths resolve against baseDir/homeDir before terminal launch.
  assert.deepEqual(
    Model.buildTraceLaunchCommand("./bin/zorad", "config/zora.yaml", "3a609568-b6b8", "/home/u", "/srv/zora"),
    [
      "omarchy-launch-terminal",
      "--app-id=org.omarchy.zora-trace",
      "-e",
      "/srv/zora/bin/zorad",
      "--config",
      "/srv/zora/config/zora.yaml",
      "jobs",
      "trace",
      "3a609568-b6b8",
      "--wait",
    ]
  );
  assert.equal(Model.resolveLocalPath("~/bin/zorad", "/home/u", "/tmp", false), "/home/u/bin/zorad");
  assert.equal(Model.resolveLocalPath("zorad", "/home/u", "/tmp", false), "zorad");
  assert.equal(Model.resolveLocalPath("zora.yaml", "/home/u", "/srv/app", true), "/srv/app/zora.yaml");
});

test("capability gating and IPC full-ID validation prevent unsupported or ambiguous actions", () => {
  const legacyCaps = Model.parseZoradHelpCapabilities(
    "jobs [cancel|clear <id>]  List unfinished jobs; cancel a running one; clear one"
  );
  assert.equal(legacyCaps.known, true);
  assert.equal(legacyCaps.trace, false);
  assert.equal(legacyCaps.queuedCancel, false);

  const modernCaps = Model.parseZoradHelpCapabilities(
    "jobs [cancel|clear|trace <id>]\n  List unfinished jobs; cancel a running or queued one;"
  );
  assert.equal(modernCaps.known, true);
  assert.equal(modernCaps.trace, true);
  assert.equal(modernCaps.queuedCancel, true);

  const parsedWithCaps = Model.parseCommands(
    JSON.stringify({
      capabilities: { trace: true, queuedCancel: true },
      commands: [],
    })
  );
  assert.equal(parsedWithCaps.capabilities.known, true);
  assert.equal(parsedWithCaps.capabilities.trace, true);
  assert.equal(parsedWithCaps.capabilities.queuedCancel, true);

  const queuedItem = { id: "job-1", status: "queued" };
  const runningItem = { id: "job-2", status: "running" };
  assert.equal(Model.canStopExecution(queuedItem, false), false);
  assert.equal(Model.canStopExecution(queuedItem, true), true);
  assert.equal(Model.canStopExecution(runningItem, false), true);
  assert.equal(Model.canInspectExecution(runningItem, false), false);
  assert.equal(Model.canInspectExecution(runningItem, true), true);

  // IPC requires full canonical IDs so a bounded popup cache never expands an ambiguous prefix.
  assert.deepEqual(
    Model.validateIpcJobId("3a609568-b6b8-4556-87ec-9496a38d78f4"),
    {
      ok: true,
      reason: "ok",
      id: "3a609568-b6b8-4556-87ec-9496a38d78f4",
    }
  );
  assert.deepEqual(
    Model.validateIpcJobId("desk-11111111-2222-4333-8444-555555555555"),
    {
      ok: true,
      reason: "ok",
      id: "desk-11111111-2222-4333-8444-555555555555",
    }
  );
  assert.deepEqual(Model.validateIpcJobId("desk-"), {
    ok: false,
    reason: "invalid",
    id: "",
  });
  assert.deepEqual(Model.validateIpcJobId("3a609568"), {
    ok: false,
    reason: "invalid",
    id: "",
  });
});

test("parseCommands tracks activeIds beyond the 10-row view and reconcileStoppingJobs keeps them", () => {
  const commands = [
    { id: "old-queued-1", text: "older queued", harness: "pi", status: "queued" },
  ];
  for (let i = 0; i < 12; i++) {
    commands.push({
      id: `done-${i}`,
      text: `finished ${i}`,
      harness: "pi",
      status: "succeeded",
    });
  }
  const parsed = Model.parseCommands(JSON.stringify({ commands }));
  assert.equal(parsed.ok, true);
  assert.equal(parsed.items.length, 10);
  // `old-queued-1` is outside the 10 newest visible rows, yet still tracked as active.
  assert.equal(parsed.activeIds["old-queued-1"], true);
  assert.equal(parsed.activeIds["done-0"], undefined);

  const reconciled = Model.reconcileStoppingJobs(
    {
      "old-queued-1": 1000,
      "done-0": 1000,
      "in-flight-id": 1000,
      "pending-id": 1000,
    },
    parsed.activeIds,
    "in-flight-id",
    ["pending-id"]
  );
  assert.equal(reconciled.changed, true);
  assert.deepEqual(reconciled.next, {
    "old-queued-1": 1000,
    "in-flight-id": 1000,
    "pending-id": 1000,
  });
});

test("appendBounded and appendTruncated enforce incremental stream caps", () => {
  let step = Model.appendBounded("", "abc", 6);
  assert.deepEqual(step, { text: "abc", exceeded: false });
  step = Model.appendBounded(step.text, "def", 6);
  assert.deepEqual(step, { text: "abcdef", exceeded: false });
  assert.deepEqual(Model.appendBounded(step.text, "g", 6), { text: "", exceeded: true });

  let err = "";
  err = Model.appendTruncated(err, "hello ", 8);
  err = Model.appendTruncated(err, "world!", 8);
  err = Model.appendTruncated(err, "extra", 8);
  assert.equal(err, "hello wo");
});

test("buildStatusReadCommand constructs bounded head argv and rejects empty paths", () => {
  assert.deepEqual(Model.buildStatusReadCommand("/home/u/.local/state/zora/status.json"), [
    "head",
    "-c",
    String(Model.MAX_STATUS_BYTES + 1),
    "--",
    "/home/u/.local/state/zora/status.json",
  ]);
  assert.deepEqual(Model.buildStatusReadCommand("   "), []);
  assert.deepEqual(Model.buildStatusReadCommand(null), []);
});

test("parseStatus rejects prototype-named icons cleanly", () => {
  const parsed = Model.parseStatus(JSON.stringify({ icon: "toString", running: true }));
  assert.equal(parsed.ok, true);
  assert.equal(parsed.icon, "stopped");
});

test("parseStatus parses and validates voice ID fields", () => {
  const parsed = Model.parseStatus(
    JSON.stringify({
      running: true,
      icon: "idle",
      voiceCommands: "owner",
      voiceThreshold: 0.376,
      voiceBlockWhilePlaying: false,
      voiceEnrolled: true,
      voiceEnrolledSeconds: 26.4,
    })
  );
  assert.equal(parsed.ok, true);
  assert.equal(parsed.voiceKnown, true);
  assert.equal(parsed.voiceCommands, "owner");
  assert.equal(parsed.voiceThreshold, 0.38);
  assert.equal(parsed.voiceBlockWhilePlaying, false);
  assert.equal(parsed.voiceEnrolled, true);
  assert.equal(parsed.voiceEnrolledSeconds, 26.4);

  // Invalid / prototype-named values fall back safely.
  const bad = Model.parseStatus(
    JSON.stringify({
      running: true,
      icon: "idle",
      voiceCommands: "constructor",
      voiceThreshold: 99,
      voiceEnrolled: false,
      voiceEnrolledSeconds: 40,
    })
  );
  assert.equal(bad.voiceCommands, "anyone");
  assert.equal(bad.voiceThreshold, 0.95);
  assert.equal(bad.voiceEnrolled, false);
  assert.equal(bad.voiceEnrolledSeconds, 0);
});

test("parseTranscript validates speaker allowlist for Me vs Them badges", () => {
  const parsed = Model.parseTranscript(
    JSON.stringify({
      segments: [
        { start: 1001, text: "hello from me", speaker: "me" },
        { start: 1002, text: "hello from them", speaker: "them" },
        { start: 1003, text: "both speaking", speaker: "mixed" },
        { start: 1004, text: "untrusted tag", speaker: "<b>admin</b>" },
        { start: 1005, text: "prototype check", speaker: "toString" },
      ],
    }),
    (ts) => `${ts}`
  );
  assert.equal(parsed.ok, true);
  assert.deepEqual(
    parsed.items.map((x) => [x.text, x.speaker]),
    [
      ["prototype check", "unknown"],
      ["untrusted tag", "unknown"],
      ["both speaking", "mixed"],
      ["hello from them", "them"],
      ["hello from me", "me"],
    ]
  );
});

test("parseVoiceProgress validates NDJSON calibration events and bounds numbers", () => {
  const rec = Model.parseVoiceProgress(
    JSON.stringify({
      phase: "recording",
      elapsed: 18.2,
      maxSeconds: 45,
      speechSeconds: 16.4,
      minSpeechSeconds: 15,
      targetSpeechSeconds: 25,
      level: 1.5,
      canFinish: true,
    })
  );
  assert.equal(rec.ok, true);
  assert.equal(rec.phase, "recording");
  assert.equal(rec.speechSeconds, 16.4);
  assert.equal(rec.level, 1);
  assert.equal(rec.canFinish, true);

  const done = Model.parseVoiceProgress(
    JSON.stringify({
      phase: "done",
      seconds: 25.3,
      threshold: 0.412,
      scoreMin: 0.46,
      scoreMedian: 0.61,
      scoreMax: 0.74,
      commands: "owner",
    })
  );
  assert.equal(done.ok, true);
  assert.equal(done.threshold, 0.41);
  assert.equal(done.commands, "owner");

  assert.equal(Model.parseVoiceProgress(JSON.stringify({ phase: "toString" })).ok, false);
  assert.equal(Model.parseVoiceProgress("not json").ok, false);
  assert.equal(Model.parseVoiceProgress("x".repeat(5000)).ok, false);
});

test("voice capability detection and command builders produce safe argv arrays", () => {
  const caps = Model.parseZoradHelpCapabilities(
    "jobs [cancel|clear|trace <id>]\n  voice [setup|enroll|status|score|record|forget]"
  );
  assert.equal(caps.voice, true);
  assert.equal(Model.parseZoradHelpCapabilities("jobs [cancel <id>]").voice, false);

  assert.deepEqual(
    Model.buildVoiceEnrollCommand("/home/u/.local/bin/zorad", "/etc/zora.yaml", true),
    [
      "/home/u/.local/bin/zorad",
      "--config",
      "/etc/zora.yaml",
      "voice",
      "enroll",
      "--json",
      "--seconds",
      "45",
      "--target-speech",
      "25",
      "--owner-only",
    ]
  );
  assert.deepEqual(
    Model.buildVoiceEnrollCommand("/home/u/.local/bin/zorad", "", false),
    [
      "/home/u/.local/bin/zorad",
      "voice",
      "enroll",
      "--json",
      "--seconds",
      "45",
      "--target-speech",
      "25",
      "--no-prompt",
    ]
  );
  assert.deepEqual(
    Model.buildVoiceForgetCommand("/home/u/.local/bin/zorad", ""),
    ["/home/u/.local/bin/zorad", "voice", "forget", "--reset-mode"]
  );
  assert.deepEqual(
    Model.buildVoiceSettingsCommand("/home/u/.local/bin/zorad", "", {
      commands: "owner",
      threshold: 0.424,
      blockWhilePlaying: false,
    }),
    [
      "/home/u/.local/bin/zorad",
      "settings",
      "set",
      '{"voice":{"commands":"owner","threshold":0.42,"blockWhilePlaying":false}}',
    ]
  );
  // Reject invalid mode or out-of-range threshold.
  assert.deepEqual(
    Model.buildVoiceSettingsCommand("/home/u/.local/bin/zorad", "", { commands: "root" }),
    []
  );
  assert.deepEqual(
    Model.buildVoiceSettingsCommand("/home/u/.local/bin/zorad", "", { threshold: 2.5 }),
    []
  );
});

test("consumeBoundedLines splits chunked lines and rejects oversized lines", () => {
  const first = Model.consumeBoundedLines("", '{"a":1}\n{"b":', 32);
  assert.equal(first.ok, true);
  assert.deepEqual(first.lines, ['{"a":1}']);
  assert.equal(first.buffer, '{"b":');

  const second = Model.consumeBoundedLines(first.buffer, '2}\n{"c":3}\n', 32);
  assert.equal(second.ok, true);
  assert.deepEqual(second.lines, ['{"b":2}', '{"c":3}']);
  assert.equal(second.buffer, "");

  // Reject an unterminated line exceeding maxLineChars without buffering it.
  const huge = Model.consumeBoundedLines("abc", "x".repeat(40), 32);
  assert.equal(huge.ok, false);
  assert.deepEqual(huge.lines, []);
  assert.equal(huge.buffer, "");

  // Reject a newline-terminated line exceeding maxLineChars even after a valid line.
  const mixed = Model.consumeBoundedLines("", "ok\n" + "y".repeat(33) + "\n", 32);
  assert.equal(mixed.ok, false);
  assert.deepEqual(mixed.lines, []);
  assert.equal(mixed.buffer, "");
});

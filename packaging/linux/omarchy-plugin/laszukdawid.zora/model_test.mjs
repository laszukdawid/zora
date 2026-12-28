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

test("parseCommands returns newest 10 entries in reverse order and clamps strings", () => {
  const commands = [];
  for (let i = 1; i <= 14; i++) {
    commands.push({
      captured_at: 1700000000 + i * 60,
      finished_at: 1700000010 + i * 60,
      harness: "pi",
      text: `command ${i} ${"x".repeat(200)}`,
      status: i === 14 ? "running" : "succeeded",
      summary: `summary ${i}`,
    });
  }

  const parsed = Model.parseCommands(JSON.stringify({ commands }), (ts) => `t:${ts}`);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.items.length, 10);
  assert.ok(parsed.items[0].prompt.startsWith("command 14 "));
  assert.equal(parsed.items[0].prompt.length, 120);
  assert.equal(parsed.items[0].time, `t:${1700000010 + 14 * 60}`);
  assert.ok(parsed.items[9].prompt.startsWith("command 5 "));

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

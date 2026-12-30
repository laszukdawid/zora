use zora_core::config::{
    Config, Harness, custom_harness, join_command, policy_problems, split_command,
};
use zora_core::detector::{tokens, units};
use zora_core::harness::{Answer, HarnessSpec, NpmShim, last_line_summary, npm_shim_target};
use zora_core::store::Store;

fn tmp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "zora-test-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    dir.join(name)
}

#[test]
fn normalizer() {
    assert_eq!(tokens("Hey, Zora!"), ["hey", "zora"]);
    assert_eq!(tokens("ZÓRA's  do-it"), ["zoras", "do", "it"]);
    assert!(tokens("…").is_empty());
    assert_eq!(tokens("Zora,fix"), ["zora", "fix"]);
    // Decomposed accent stays with its letter.
    assert_eq!(tokens("Zo\u{0301}ra"), ["zora"]);
    let u = units("(hey) Zora,fix");
    assert_eq!(u[0].leading, "(");
    assert_eq!(u[0].original, "hey)");
}

#[test]
fn config_defaults_fill_missing_keys_and_v1_files_load() {
    let c: Config = serde_json::from_value(serde_json::json!({"capture":{"maxChars":10},"harnesses":{"c":{"workspace":std::env::temp_dir()}},"defaultHarness":"c"})).unwrap();
    assert_eq!(c.capture.max_chars, 10);
    assert_eq!(c.capture.hold_back_seconds, 1.5);
    assert_eq!(c.harnesses["c"].program(), "claude");
    assert!(c.validate().is_empty(), "{:?}", c.validate());
    // A v1 Swift config (written with sortedKeys) still parses.
    let v1 = r#"{"capture":{"holdBackSeconds":1.5,"maxChars":4000,"maxGapSeconds":30,"timeoutSeconds":180},
      "defaultHarness":"claude","dictation":{"bundleIDs":["com.typewhisper.mac"],"padSeconds":1},"dryRun":true,
      "harnesses":{"claude":{"allowedTools":[],"args":[],"env":{},"executable":"claude","extraArgs":[],"type":"claude","workspace":""}},
      "jobs":{"maxAgeSeconds":600,"maxQueue":8,"timeoutSeconds":900},"locale":"en-US",
      "notifications":{"log":["*"]},"path":"/usr/bin","phrases":{"cancel":["zora cancel"],"end":["do it zora"],"start":["hey zora"]},
      "retentionHours":4,"speechDetector":true}"#;
    let c: Config = serde_json::from_str(v1).unwrap();
    assert_eq!(c.dictation.bundle_ids, ["com.typewhisper.mac"]);
    assert!(c.validate().is_empty(), "{:?}", c.validate());
}

#[test]
fn config_rejects_permission_bypass_everywhere() {
    let mut c = Config {
        dry_run: true,
        ..Config::default()
    };
    c.harnesses.insert("claude".into(), Harness::default());
    c.harnesses.get_mut("claude").unwrap().extra_args =
        vec!["--dangerously-skip-permissions".into()];
    assert_eq!(c.validate().len(), 1);
    c.harnesses.get_mut("claude").unwrap().extra_args.clear();
    c.harnesses.get_mut("claude").unwrap().allowed_tools =
        vec!["Read".into(), "--permission-mode=bypassPermissions".into()];
    assert_eq!(c.validate().len(), 2);
    c.harnesses.get_mut("claude").unwrap().allowed_tools = vec![];
    c.harnesses.get_mut("claude").unwrap().permission_mode = Some("bypassPermissions".into());
    assert_eq!(c.validate().len(), 2);
    c.harnesses.get_mut("claude").unwrap().permission_mode = Some("acceptEdits".into());
    c.harnesses.insert(
        "x".into(),
        Harness {
            kind: "argv".into(),
            executable: "x".into(),
            args: vec!["run".into()],
            ..Harness::default()
        },
    );
    assert_eq!(c.validate(), ["harnesses.x.args must contain \"{prompt}\""]);
}

#[test]
fn builtin_agents_build_their_own_command_lines() {
    let config = Config::default();
    let codex = Harness {
        extra_args: vec!["-m".into(), "o9".into()],
        ..Harness::preset("codex").unwrap()
    };
    let spec = HarnessSpec::from_config("codex", &codex, &config);
    assert_eq!(spec.executable, "codex");
    assert_eq!(
        spec.argv("review"),
        [
            "exec",
            "--sandbox",
            "workspace-write",
            "-m",
            "o9",
            "--",
            "review"
        ]
    );
    let pi = HarnessSpec::from_config("pi", &Harness::preset("pi").unwrap(), &config);
    assert_eq!(
        (pi.executable.as_str(), pi.argv("x")),
        ("pi", vec!["-p".to_string(), "x".into()])
    );
    assert_eq!(pi.answer, Answer::Stdout);
    let agy = Harness {
        extra_args: vec!["--mode".into(), "accept-edits".into()],
        ..Harness::preset("agy").unwrap()
    };
    let mut agy_spec = HarnessSpec::from_config("agy", &agy, &config);
    assert_eq!(agy_spec.executable, "agy");
    assert_eq!(agy_spec.answer, Answer::Stdout);
    assert_eq!(
        agy_spec.argv("review"),
        [
            "--output-format",
            "text",
            "--mode",
            "accept-edits",
            "-p",
            "review"
        ]
    );
    // "answer me" strips configured --mode and forces read-only plan mode.
    let agy_answer = agy_spec.for_turn(true, "sess-1", false);
    assert_eq!(
        agy_answer.argv("what is this?"),
        [
            "--mode",
            "plan",
            "--output-format",
            "text",
            "-p",
            "what is this?"
        ]
    );
    assert_eq!(
        agy_spec.with_context("review", Some("ctx")),
        "ctx\nThe command:\nreview"
    );
    assert_eq!(agy.spoken_names(), ["antigravity", "agy", "agi"]);
    // The whole reply is the summary, even when it looks like Claude's JSON.
    let r = pi.summarize(0, "{\"result\":\"x\"}\nDone.\n", "");
    assert_eq!(r.summary, "{\"result\":\"x\"}\nDone.");
    // An executable set by hand wins over the type's own.
    let mine = Harness {
        executable: "/opt/pi".into(),
        ..Harness::preset("pi").unwrap()
    };
    assert_eq!(
        HarnessSpec::from_config("pi", &mine, &config).executable,
        "/opt/pi"
    );
    assert!(Harness::preset("argv").is_none());
    // The talk agent keeps the worker's model settings and none of its tools or extensions.
    let worker = Harness {
        extra_args: [
            "--model",
            "openai/x",
            "--tools",
            "read,bash",
            "-e",
            "ext.ts",
            "--thinking=low",
        ]
        .map(String::from)
        .to_vec(),
        ..Harness::preset("pi").unwrap()
    };
    let talk = HarnessSpec::talk("talk", &worker, &config, "/tmp/talk").argv("hi");
    assert!(talk.contains(&"--no-tools".to_string()));
    assert!(talk.windows(2).any(|w| w == ["--model", "openai/x"]));
    assert!(talk.windows(2).any(|w| w == ["--thinking", "low"]));
    for gone in ["--tools", "read,bash", "-e", "ext.ts"] {
        assert!(!talk.contains(&gone.to_string()), "{gone} in {talk:?}");
    }
    assert_eq!(talk.last().map(String::as_str), Some("hi"));
    // An old argv entry without an executable ran claude, and still does.
    let legacy: Harness =
        serde_json::from_value(serde_json::json!({"type": "argv", "args": ["-p", "{prompt}"]}))
            .unwrap();
    assert_eq!(legacy.program(), "claude");
    assert!(policy_problems("old", &legacy).is_empty());
}

#[test]
fn codex_bypass_flags_and_claude_only_options_are_rejected() {
    for extra in [
        "--dangerously-bypass-approvals-and-sandbox",
        "--sandbox=danger-full-access",
        "--yolo",
        "--ignore-rules",
    ] {
        let mut c = Config {
            dry_run: true,
            ..Config::default()
        };
        let mut h = Harness::preset("codex").unwrap();
        h.extra_args = vec![extra.into()];
        c.harnesses.insert("codex".into(), h);
        assert_eq!(c.validate().len(), 1, "{extra}");
    }
    for (kind, flag) in [
        ("pi", "-a"),
        ("pi", "--approve"),
        ("codex", "--ignore-rules"),
        ("codex", "--trust"),
        ("codex", "--cd=/"),
        ("codex", "-C/"),
        ("codex", "--add-dir"),
        ("codex", "--worktree"),
        ("agy", "--add-dir"),
        ("agy", "--add-dir=/tmp"),
        ("agy", "--dangerously-skip-permissions"),
    ] {
        let h = Harness {
            extra_args: vec![flag.into()],
            ..Harness::preset(kind).unwrap()
        };
        assert_eq!(policy_problems(kind, &h).len(), 1, "{kind} {flag}");
        // The same agent started as a custom command is held to the same rules.
        let h = custom_harness(&format!("/usr/local/bin/{kind} {flag}"), "").unwrap();
        assert_eq!(policy_problems("custom", &h).len(), 1, "{kind} {flag}");
    }
    // Codex's -a is its approval policy, not Pi's trust flag.
    let h = custom_harness("codex exec -a never", "").unwrap();
    assert!(policy_problems("custom", &h).is_empty());
    let mut c = Config {
        dry_run: true,
        ..Config::default()
    };
    let mut h = Harness::preset("pi").unwrap();
    h.permission_mode = Some("acceptEdits".into());
    c.harnesses.insert("pi".into(), h);
    assert_eq!(c.validate().len(), 1);
}

#[test]
fn codex_needs_a_git_repository_unless_told_otherwise() {
    let ws = tmp("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let mut c = Config {
        default_harness: "codex".into(),
        ..Config::default()
    };
    let mut h = Harness::preset("codex").unwrap();
    h.workspace = ws.to_string_lossy().into_owned();
    c.harnesses.insert("codex".into(), h);
    let p = c.validate();
    assert!(p.len() == 1 && p[0].contains("Git repository"), "{p:?}");
    c.harnesses.get_mut("codex").unwrap().extra_args = vec!["--skip-git-repo-check".into()];
    assert!(c.validate().is_empty());
    c.harnesses.get_mut("codex").unwrap().extra_args.clear();
    std::fs::create_dir_all(ws.parent().unwrap().join(".git")).unwrap();
    assert!(c.validate().is_empty());
}

#[test]
fn custom_commands_split_like_a_shell_without_one() {
    assert_eq!(
        split_command(r#"opencode  run -m 'a b' "say \"hi\" \\ there" C:\x\y.exe {prompt}"#)
            .unwrap(),
        [
            "opencode",
            "run",
            "-m",
            "a b",
            r#"say "hi" \\ there"#,
            r"C:\x\y.exe",
            "{prompt}"
        ]
    );
    assert_eq!(split_command("a ''").unwrap(), ["a", ""]);
    assert!(split_command("a 'b").is_err());
    assert!(split_command("a \"b").is_err());
    // Windows paths pasted in double quotes keep every backslash; pairs before a quote halve.
    assert_eq!(
        split_command(r#""\\server\share\a b.exe" "C:\dir\\" x"#).unwrap(),
        [r"\\server\share\a b.exe", r"C:\dir\", "x"]
    );
    assert!(split_command(r#""C:\dir\""#).is_err());
    for argv in [
        vec!["opencode", "run", "{prompt}"],
        vec![r"C:\Program Files\x.exe", "it's", r#"say "hi" \"#, ""],
        vec![r"\\srv\it's dir\", r#"a\"b"#, r#"\\"\"#],
    ] {
        let argv: Vec<String> = argv.into_iter().map(String::from).collect();
        assert_eq!(split_command(&join_command(&argv)).unwrap(), argv);
    }
    let h = custom_harness("opencode run", "~/p").unwrap();
    assert_eq!(
        (h.kind.as_str(), h.executable.as_str()),
        ("argv", "opencode")
    );
    assert_eq!(h.args, ["run", "{prompt}"]);
    assert_eq!(
        custom_harness("x {prompt} -v", "").unwrap().args,
        ["{prompt}", "-v"]
    );
    assert!(custom_harness("   ", "").is_err());
    // A blank or placeholder program would fall back to claude; it's refused instead.
    assert!(custom_harness("'' run", "").is_err());
    assert!(custom_harness("{prompt} x", "").is_err());
}

#[test]
fn config_rejects_harness_env_that_would_inject_variables() {
    for (k, v) in [("A=B", "1"), ("", "1"), ("A\0B", "1"), ("A", "1\0B=2")] {
        let mut c = Config {
            dry_run: true,
            ..Config::default()
        };
        c.harnesses
            .get_mut("pi")
            .unwrap()
            .env
            .insert(k.into(), v.into());
        assert_eq!(c.validate().len(), 1, "{k:?}={v:?}");
    }
}

#[test]
fn pi_is_the_default_agent() {
    let c = Config::default();
    assert_eq!(c.default_harness, "pi");
    assert_eq!(c.harnesses["pi"].program(), "pi");
}

#[test]
fn config_requires_workspace_unless_dry_run() {
    let mut c = Config::default();
    assert!(!c.validate().is_empty());
    c.dry_run = true;
    assert!(c.validate().is_empty());
}

#[test]
fn harness_argv_and_summaries() {
    let mut h = Harness {
        permission_mode: Some("acceptEdits".into()),
        allowed_tools: vec!["Read".into()],
        ..Harness::default()
    };
    h.workspace = "/tmp".into();
    let spec = HarnessSpec::from_config("claude", &h, &Config::default());
    assert_eq!(
        spec.argv("do x; rm -rf / $(id)"),
        [
            "-p",
            "do x; rm -rf / $(id)",
            "--output-format",
            "text",
            "--permission-mode",
            "acceptEdits",
            "--allowedTools",
            "Read"
        ]
    );
    let ok = spec.summarize(0, r#"{"result":"Added tests","is_error":false}"#, "");
    assert!(ok.success && ok.summary == "Added tests");
    assert!(
        !spec
            .summarize(0, r#"{"result":"nope","is_error":true}"#, "")
            .success
    );
    let r = last_line_summary(3, "", "boom\n");
    assert_eq!((r.success, r.summary.as_str()), (false, "exit 3: boom"));
}

/// What npm's cmd-shim writes (`writeShim_` in lib/index.js): `pathext_inline` is its current main, otherwise
/// 6.x to 8.x (8.0.0 ships with npm 11). `vars` and `args` come from the target's shebang.
fn cmd_shim(target: &str, shebang: Option<(&str, &str, &str)>, pathext_inline: bool) -> String {
    let head = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n";
    let target = format!("\"%dp0%\\{target}\"");
    let Some((vars, prog, args)) = shebang else {
        return format!("{head}{target}   %*\r\n");
    };
    let vars: String = vars
        .split_whitespace()
        .map(|v| format!("@SET {v}\r\n"))
        .collect();
    let (else_extra, inline) = if pathext_inline {
        ("", "set PATHEXT=%PATHEXT:;.JS;=;% & ")
    } else {
        ("  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n", "")
    };
    format!(
        "{head}{vars}\r\nIF EXIST \"%dp0%\\{prog}.exe\" (\r\n  SET \"_prog=%dp0%\\{prog}.exe\"\r\n) ELSE (\r\n  SET \"_prog={prog}\"\r\n\
         {else_extra})\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & {inline}\"%_prog%\" {args} {target} %*\r\n"
    )
}

#[test]
fn npm_shims_resolve_to_what_they_start() {
    let cli = "node_modules\\@anthropic-ai\\claude-code\\cli.js";
    for inline in [false, true] {
        assert_eq!(
            npm_shim_target(&cmd_shim(cli, Some(("", "node", "")), inline)),
            Some(NpmShim::Node(cli.into()))
        );
        // LF line endings (a checkout that converted them) parse the same.
        assert_eq!(
            npm_shim_target(&cmd_shim(cli, Some(("", "node", "")), inline).replace("\r\n", "\n")),
            Some(NpmShim::Node(cli.into()))
        );
        // Interpreter flags, variables or another interpreter would be dropped or changed: refused.
        assert_eq!(
            npm_shim_target(&cmd_shim(cli, Some(("", "node", "--inspect")), inline)),
            None
        );
        assert_eq!(
            npm_shim_target(&cmd_shim(cli, Some(("NODE_OPTIONS=x", "node", "")), inline)),
            None
        );
        assert_eq!(
            npm_shim_target(&cmd_shim(cli, Some(("", "python", "")), inline)),
            None
        );
    }
    let exe = "node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe";
    assert_eq!(
        npm_shim_target(&cmd_shim(exe, None, false)),
        Some(NpmShim::Program(exe.into()))
    );
    assert_eq!(
        npm_shim_target(&cmd_shim("node_modules\\x\\run.ps1", None, false)),
        None
    );
    // A quoted path elsewhere in the file is not the invocation.
    let edited = cmd_shim(cli, Some(("", "node", "")), true).replace(
        "CALL :find_dp0\r\n",
        "CALL :find_dp0\r\nREM \"%dp0%\\evil.exe\"\r\n",
    );
    assert_eq!(npm_shim_target(&edited), None);
    assert_eq!(npm_shim_target("@echo off\r\nrun.exe %*\r\n"), None);
}

#[test]
fn store_batches_prunes_both_tables_and_keeps_live_jobs() {
    let path = tmp("z.sqlite");
    let mut s = Store::open(&path, false).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    s.append(1, now - 7200.0, now - 7190.0, "old", "speech", "unknown");
    s.append(1, now - 5.0, now - 4.0, "new", "speech", "unknown");
    s.record_command("a", "cmd", "h", "succeeded");
    s.record_command("b", "live", "h", "running");
    assert_eq!(
        s.segments_since(0.0)
            .iter()
            .map(|x| x.text.as_str())
            .collect::<Vec<_>>(),
        ["old", "new"]
    );
    s.maintenance(3600.0);
    assert_eq!(s.segments_since(0.0).len(), 1);
    s.maintenance(0.0001);
    // Finished commands are pruned; a running job is kept until it is final.
    assert_eq!(s.count("commands"), 1);
    assert!(s.take_failure().is_none());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

#[test]
fn store_retag_owner_and_read_only() {
    let path = tmp("z.sqlite");
    let mut s = Store::open(&path, false).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    s.append(1, now - 2.0, now - 1.0, "dictated", "speech", "unknown");
    s.retag_dictation(now - 3.0, now);
    assert_eq!(s.segments_since(0.0)[0].kind, "dictation");
    s.record_command("j", "c", "h", "queued");
    s.set_job_owner("j", "boot", 10, 11, 12, 13).unwrap();
    assert!(s.set_job_owner("missing", "boot", 1, 1, 1, 1).is_err());
    let jobs = s.non_final_jobs().unwrap();
    assert_eq!(
        (jobs[0].status.as_str(), jobs[0].job_pgid),
        ("starting", Some(12))
    );
    drop(s);
    let mut r = Store::open(&path, true).unwrap();
    assert_eq!(r.segments_since(0.0).len(), 1);
    assert_eq!(r.non_final_jobs().unwrap().len(), 1);
}

#[test]
fn store_persists_session_workspace_and_looks_up_by_prefix() {
    let path = tmp("meta.sqlite");
    let mut s = Store::open(&path, false).unwrap();
    s.record_command_with_meta(
        "abcd1234-5678-4000-8000-000000000001",
        "check tests",
        "pi",
        "running",
        Some("sess-9999"),
        Some("/tmp/project"),
    );
    let rows = s.command_rows(0.0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id.as_deref(), Some("sess-9999"));
    assert_eq!(rows[0].workspace.as_deref(), Some("/tmp/project"));
    assert_eq!(
        s.command_by_prefix("abcd1234").unwrap().unwrap().id,
        "abcd1234-5678-4000-8000-000000000001"
    );
    // Prefix lookup must treat SQL LIKE wildcards literally and reject ambiguous prefixes.
    assert!(s.command_by_prefix("%").unwrap().is_none());
    assert!(s.command_by_prefix("abcd_234").unwrap().is_none());
    s.record_command_with_meta(
        "abcd9999-5678-4000-8000-000000000002",
        "second",
        "pi",
        "queued",
        None,
        None,
    );
    let err = s.command_by_prefix("abcd").unwrap_err();
    assert!(err.contains("ambiguous job id"), "{err}");
    assert_eq!(
        s.command_by_id("abcd1234-5678-4000-8000-000000000001")
            .unwrap()
            .unwrap()
            .id,
        "abcd1234-5678-4000-8000-000000000001"
    );
    assert!(
        s.command_ids()
            .unwrap()
            .contains("abcd1234-5678-4000-8000-000000000001")
    );

    // Legacy read-only database without session_id/workspace columns still reads cleanly.
    let legacy = tmp("legacy.sqlite");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&legacy).unwrap();
    conn.execute_batch(
        "CREATE TABLE segments(id INTEGER PRIMARY KEY, session INTEGER NOT NULL, start_wall REAL NOT NULL, end_wall REAL NOT NULL, text TEXT NOT NULL, kind TEXT NOT NULL);
         CREATE TABLE commands(id TEXT PRIMARY KEY, captured_wall REAL NOT NULL, text TEXT NOT NULL, harness TEXT NOT NULL, status TEXT NOT NULL, exit_code INTEGER, finished_wall REAL, summary TEXT);
         INSERT INTO commands VALUES('old-job-1', 100.0, 'hello', 'pi', 'succeeded', 0, 105.0, 'hi');",
    )
    .unwrap();
    drop(conn);
    let ro = Store::open(&legacy, true).unwrap();
    let row = ro.command_by_prefix("old-job").unwrap().unwrap();
    assert_eq!(row.id, "old-job-1");
    assert_eq!(row.session_id, None);
    assert_eq!(row.workspace, None);
}

mod coordinator_regressions {
    use zora_core::clock::{SECOND, secs};
    use zora_core::config::Config;
    use zora_core::coordinator::{Coordinator, Effect, Input};
    use zora_core::model::Segment;
    use zora_core::suppression::DictationSignal;

    fn say(c: &mut Coordinator, text: &str, start: i64, end: i64, now: i64) -> Vec<Effect> {
        c.handle(
            Input::Segment(Segment {
                generation: 0,
                session: 1,
                start,
                end,
                text: text.into(),
                voice: None,
                playback: false,
            }),
            now,
        )
    }

    fn setup() -> (Coordinator, i64) {
        let mut cfg = Config::default();
        cfg.capture.hold_back_seconds = 0.0;
        let t0 = secs(10_000.0);
        let mut c = Coordinator::new(&cfg, t0);
        c.handle(
            Input::Dictation(DictationSignal::Health {
                healthy: true,
                at: t0,
            }),
            t0,
        );
        (c, t0)
    }

    #[test]
    fn late_sync_reply_never_dispatches() {
        let (mut c, t0) = setup();
        let now = t0 + 10 * SECOND;
        say(
            &mut c,
            "Hey Zora x. Do it Zora.",
            now - 2 * SECOND,
            now - SECOND,
            now,
        );
        let fx = c.handle(Input::Tick, now);
        let id = fx
            .iter()
            .find_map(|e| {
                if let Effect::Sync { id, .. } = e {
                    Some(*id)
                } else {
                    None
                }
            })
            .unwrap();
        // Reply arrives 5 s later with no tick in between.
        let late = now + 5 * SECOND;
        let fx = c.handle(
            Input::Synced {
                id,
                at: late,
                healthy: true,
                capturing: false,
            },
            late,
        );
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::Dispatch(_))),
            "{fx:?}"
        );
    }

    #[test]
    fn speech_older_than_the_history_horizon_is_store_only() {
        let (mut c, t0) = setup();
        let now = t0 + 2000 * SECOND;
        c.handle(Input::Tick, t0 + 1000 * SECOND);
        c.handle(Input::Tick, now);
        let old = t0 + 1200 * SECOND;
        let fx = say(&mut c, "Hey Zora x. Do it Zora.", old, old + SECOND, now);
        assert!(
            fx.iter().all(|e| matches!(e, Effect::Store { .. })),
            "{fx:?}"
        );
    }

    #[test]
    fn extreme_unknown_interval_does_not_panic() {
        let (mut c, t0) = setup();
        c.handle(
            Input::Dictation(DictationSignal::Unknown {
                from: i64::MIN,
                to: t0 + SECOND,
            }),
            t0 + SECOND,
        );
        let fx = say(
            &mut c,
            "Hey Zora x. Do it Zora.",
            t0 + 5 * SECOND,
            t0 + 6 * SECOND,
            t0 + 6 * SECOND,
        );
        assert!(!fx.iter().any(|e| matches!(e, Effect::Dispatch(_))));
    }
}

#[test]
fn flush_reports_a_failed_commit_and_keeps_the_batch() {
    let path = tmp("z.sqlite");
    let mut s = Store::open(&path, false).unwrap();
    s.append(1, 1.0, 2.0, "kept", "speech", "unknown");
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(s.flush().is_err());
    blocker.execute_batch("COMMIT").unwrap();
    assert!(s.flush().is_ok());
    assert_eq!(s.segments_since(0.0).len(), 1);
}

#[test]
fn claude_event_array_output_is_summarized_from_the_result_event() {
    let spec = HarnessSpec::from_config(
        "claude",
        &Harness {
            workspace: "/tmp".into(),
            ..Harness::default()
        },
        &Config::default(),
    );
    let out = r#"[{"type":"system","subtype":"init"},{"type":"assistant","message":{}},{"type":"result","subtype":"success","is_error":false,"result":"Wrote ~/zora-workspace/test.txt"}]"#;
    let r = spec.summarize(0, out, "");
    assert!(r.success);
    assert_eq!(r.summary, "Wrote ~/zora-workspace/test.txt");
    let err = r#"[{"type":"system"},{"type":"result","is_error":true,"result":"boom"}]"#;
    assert!(!spec.summarize(0, err, "").success);
}

#[test]
fn okay_zora_do_it_ends_rather_than_restarts_with_user_aliases() {
    use zora_core::detector::{CommandDetector, DetectorConfig, DetectorOutput};
    use zora_core::model::Segment;
    let start = ["hey zora", "okay zora", "ok zora", "hey zara"].map(String::from);
    let end = ["do it zora", "zora do it", "do resora"].map(String::from);
    let cancel = ["zora cancel".to_string()];
    let mut d = CommandDetector::new(DetectorConfig::new(
        &start, &end, &cancel, 180.0, 30.0, 4000,
    ));
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let out = d.feed(&seg("Hey Zara, run the tests. Okay Zora, do it."));
    let cmds: Vec<_> = out
        .iter()
        .filter_map(|o| {
            if let DetectorOutput::Command(c) = o {
                Some(c.text.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(cmds, ["run the tests. Okay"]);
    let mut d = CommandDetector::new(DetectorConfig::new(
        &start, &end, &cancel, 180.0, 30.0, 4000,
    ));
    let out = d.feed(&seg("Hey Zora, check delivery. Do resora."));
    assert!(
        out.iter()
            .any(|o| matches!(o, DetectorOutput::Command(c) if c.text == "check delivery"))
    );
}

#[test]
fn claude_output_truncated_at_the_front_still_yields_the_answer() {
    let spec = HarnessSpec::from_config(
        "claude",
        &Harness {
            workspace: "/tmp".into(),
            ..Harness::default()
        },
        &Config::default(),
    );
    let tail = r#"ols":["Task","Bash"]},{"type":"assistant","message":{}},{"type":"result","subtype":"success","is_error":false,"result":"The delivery assistant is running."}]"#;
    let r = spec.summarize(0, tail, "");
    assert!(r.success);
    assert_eq!(r.summary, "The delivery assistant is running.");
}

#[test]
fn name_sound_alikes_match_but_other_words_do_not() {
    use zora_core::detector::name_like;
    for t in ["zora", "zara", "zura", "sora", "zorra", "zorah", "zor"] {
        assert!(name_like(t, "zora"), "{t}");
    }
    for t in [
        "dora", "nora", "zero", "zoo", "sorted", "resora", "the", "a",
    ] {
        assert!(!name_like(t, "zora"), "{t}");
    }
}

#[test]
fn misheard_name_still_delimits_a_command() {
    let mut cfg = Config::default();
    cfg.capture.hold_back_seconds = 0.0;
    let mut d = zora_core::detector::CommandDetector::new(cfg.detector_config());
    let seg = |t: &str, s: i64| zora_core::model::Segment {
        generation: 0,
        session: 1,
        start: s,
        end: s + 1,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let mut out = d.feed(&seg("Hey, Zora, reply with just the word palm.", 0));
    out.extend(d.feed(&seg("Do it, Zura.", 2)));
    assert!(out.iter().any(|o| matches!(o, zora_core::detector::DetectorOutput::Command(c) if c.text == "reply with just the word palm")), "{out:?}");
}

#[test]
fn any_configured_name_fills_the_name_slot() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    let cfg = Config {
        wake_names: vec!["zora".into(), "nova".into(), "jarvis".into()],
        ..Config::default()
    };
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    for (said, want) in [
        ("Hey Nova, list my tasks. Do it, Nova.", "list my tasks"),
        ("Hey Jarvis, open the log. Do it Jarvis.", "open the log"),
        ("Hey Zora, mixed names. Do it, Nova.", "mixed names"),
    ] {
        let mut d = CommandDetector::new(cfg.detector_config());
        let out = d.feed(&seg(said));
        assert!(
            out.iter()
                .any(|o| matches!(o, DetectorOutput::Command(c) if c.text == want)),
            "{said}: {out:?}"
        );
    }
    // A name that is not configured does not trigger.
    let mut d = CommandDetector::new(cfg.detector_config());
    assert!(
        d.feed(&seg("Hey Alexa, list my tasks. Do it, Alexa."))
            .is_empty()
    );
    let mut bad = Config {
        dry_run: true,
        ..Config::default()
    };
    bad.wake_names = vec!["hey you".into()];
    assert!(bad.validate().iter().any(|p| p.contains("wakeNames")));
}

mod early_listening {
    use zora_core::clock::{SECOND, secs};
    use zora_core::config::Config;
    use zora_core::coordinator::{Coordinator, Effect, Input};
    use zora_core::model::{DiscardReason, Segment, ZoraEvent};
    use zora_core::suppression::DictationSignal;

    fn listening(fx: &[Effect]) -> usize {
        fx.iter()
            .filter(|e| matches!(e, Effect::Notify(ZoraEvent::CaptureStarted)))
            .count()
    }

    fn setup() -> (Coordinator, i64) {
        let t0 = secs(10_000.0);
        let mut c = Coordinator::new(&Config::default(), t0);
        c.handle(
            Input::Dictation(DictationSignal::Health {
                healthy: true,
                at: t0,
            }),
            t0,
        );
        (c, t0)
    }

    #[test]
    fn live_text_announces_listening_once_and_the_final_does_not_repeat_it() {
        let (mut c, t0) = setup();
        let now = t0 + 10 * SECOND;
        assert_eq!(
            listening(&c.handle(
                Input::Partial {
                    text: "Hey Nova".into()
                },
                now
            )),
            1
        );
        assert_eq!(
            listening(&c.handle(
                Input::Partial {
                    text: "Hey Nova, add a".into()
                },
                now + SECOND / 2
            )),
            0
        );
        let seg = Segment {
            generation: 0,
            session: 1,
            start: now - SECOND,
            end: now + 2 * SECOND,
            text: "Hey Nova, add a task.".into(),
            voice: None,
            playback: false,
        };
        let fx = c.handle(Input::Segment(seg), now + 3 * SECOND);
        assert_eq!(listening(&fx), 0, "{fx:?}");
        assert!(c.is_capturing());
    }

    #[test]
    fn live_text_before_coverage_announces_nothing() {
        let (mut c, t0) = setup();
        let fx = c.handle(
            Input::Partial {
                text: "Hey Zora".into(),
            },
            t0 + SECOND,
        );
        assert_eq!(listening(&fx), 0, "{fx:?}");
    }

    #[test]
    fn an_announced_capture_that_cannot_be_matched_is_reported_discarded() {
        let (mut c, t0) = setup();
        let now = t0 + 10 * SECOND;
        assert_eq!(
            listening(&c.handle(
                Input::Partial {
                    text: "Hey Zora".into()
                },
                now
            )),
            1
        );
        c.handle(Input::Dictation(DictationSignal::Began(now)), now);
        c.handle(
            Input::Dictation(DictationSignal::Ended(now + SECOND)),
            now + SECOND,
        );
        let seg = Segment {
            generation: 0,
            session: 1,
            start: now - SECOND,
            end: now + SECOND,
            text: "Hey Zora, say hi.".into(),
            voice: None,
            playback: false,
        };
        let fx = c.handle(Input::Segment(seg), now + 2 * SECOND);
        assert!(
            fx.iter().any(|e| matches!(
                e,
                Effect::Notify(ZoraEvent::CaptureDiscarded {
                    reason: DiscardReason::Dictation
                })
            )),
            "{fx:?}"
        );
        assert!(!c.is_capturing());
    }

    #[test]
    fn live_text_is_ignored_while_dictating_or_without_a_wake_phrase() {
        let (mut c, t0) = setup();
        let now = t0 + 10 * SECOND;
        assert_eq!(
            listening(&c.handle(
                Input::Partial {
                    text: "we should ship on friday".into()
                },
                now
            )),
            0
        );
        c.handle(Input::Dictation(DictationSignal::Began(now)), now);
        assert_eq!(
            listening(&c.handle(
                Input::Partial {
                    text: "Hey Zora".into()
                },
                now + SECOND
            )),
            0
        );
    }
}

#[test]
fn every_cancel_phrase_works_with_every_name() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::{DiscardReason, Segment};
    let cfg = Config::default();
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    for said in [
        "Hey Zora, wipe it. Dismiss Zora.",
        "Hey Nova, wipe it. Stop it, Nova.",
        "Hey Zora, wipe it. Stop Zora!",
        "Hey Nova, wipe it. Never mind, Nova.",
    ] {
        let mut d = CommandDetector::new(cfg.detector_config());
        let out = d.feed(&seg(said));
        assert!(
            out.contains(&DetectorOutput::Discarded(DiscardReason::Cancelled)),
            "{said}: {out:?}"
        );
        assert!(
            !out.iter().any(|o| matches!(o, DetectorOutput::Command(_))),
            "{said}"
        );
    }
    // Outside a capture, a cancel phrase is ordinary speech.
    let mut d = CommandDetector::new(cfg.detector_config());
    assert!(d.feed(&seg("We should stop Zora from beeping.")).is_empty());
}

#[test]
fn greeting_fused_onto_the_name_still_wakes_zora() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    let cfg = Config::default();
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    for (said, want) in [
        (
            "Hazora, figure out the project. Do it, Zora.",
            "figure out the project",
        ),
        ("Heyzora check mail. Do it Zora.", "check mail"),
        ("Anova, list tasks. Do it, Nova.", "list tasks"),
    ] {
        let mut d = CommandDetector::new(cfg.detector_config());
        let out = d.feed(&seg(said));
        assert!(
            out.iter()
                .any(|o| matches!(o, DetectorOutput::Command(c) if c.text == want)),
            "{said}: {out:?}"
        );
        assert!(cfg.detector_config().mentions_start(said), "{said}");
    }
    // Ordinary words that merely end in letters like a name do not wake it.
    let mut d = CommandDetector::new(cfg.detector_config());
    assert!(
        d.feed(&seg(
            "The hazard report and the casanova movie. Do it, Zora."
        ))
        .is_empty()
    );
}

#[test]
fn fused_and_misheard_answer_me_zora_ends_capture() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    let cfg = Config::default();
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    for said in [
        "Hey Zara, what is the current weather outside? Answered mizora.",
        "Hey Zora, what is the current weather outside? Ansermi, zora.",
        "Hey Zora, what is the current weather outside? Answerme zora.",
        "Hey Zora, what is the current weather outside? Answer mizora.",
        "Hey Zora, what is the current weather outside? Answer mezora.",
        "Hey Zora, what is the current weather outside? Answered me, zora.",
        "Hey Zora, what is the current weather outside? Ansermizora.",
        "Hey Nova, what is the current weather outside? Answered minova.",
        "Hey Zora, what is the current weather outside? Ansermi.",
    ] {
        let mut d = CommandDetector::new(cfg.detector_config());
        let out = d.feed(&seg(said));
        assert!(
            out.iter().any(|o| matches!(
                o,
                DetectorOutput::Command(c)
                    if c.answer && c.text == "what is the current weather outside"
            )),
            "{said}: {out:?}"
        );
    }

    // Without the assistant's name, ordinary past-tense "answered me" or "answer my" must not end a capture early.
    for (said, want) in [
        (
            "Hey Zora, has John answered me yet? Do it, Zora.",
            "has John answered me yet",
        ),
        (
            "Hey Zora, please answer my email. Do it, Zora.",
            "please answer my email",
        ),
    ] {
        let mut d = CommandDetector::new(cfg.detector_config());
        let out = d.feed(&seg(said));
        assert!(
            out.iter()
                .any(|o| matches!(o, DetectorOutput::Command(c) if !c.answer && c.text == want)),
            "{said}: {out:?}"
        );
    }

    // Even when "answer me" is listed before "answer me zora", the longer span consumes the trailing name.
    let mut reversed = Config::default();
    reversed.phrases.answer_end = vec!["answer me".into(), "answer me zora".into()];
    let mut d = CommandDetector::new(reversed.detector_config());
    let out = d.feed(&seg("Hey Zora, status? Ansermi, zora."));
    assert!(
        out.iter()
            .any(|o| matches!(o, DetectorOutput::Command(c) if c.answer && c.text == "status")),
        "{out:?}"
    );
    // Trailing "zora" was consumed, so a follow-up "do it" doesn't treat it as a leftover token.
    assert!(!d.is_capturing());
}

#[test]
fn claude_plain_text_answer_is_the_whole_summary() {
    let spec = HarnessSpec::from_config(
        "claude",
        &Harness {
            workspace: "/tmp".into(),
            ..Harness::default()
        },
        &Config::default(),
    );
    assert!(
        spec.argv("x")
            .windows(2)
            .any(|w| w == ["--output-format", "text"])
    );
    let r = spec.summarize(0, "I sent \"hi\" to Tyler.\n\nLink: https://example\n", "");
    assert!(r.success);
    assert_eq!(
        r.summary,
        "I sent \"hi\" to Tyler.\n\nLink: https://example"
    );
    let f = spec.summarize(1, "Error: not logged in\n", "");
    assert!(!f.success && f.summary.starts_with("exit 1: Error"));
}

#[test]
fn stop_it_outside_a_capture_targets_the_running_job() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::{DiscardReason, Segment};
    let cfg = Config::default();
    let seg = |t: &str| Segment {
        generation: 0,
        session: 1,
        start: 0,
        end: 1_000_000_000,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let mut d = CommandDetector::new(cfg.detector_config());
    assert_eq!(
        d.feed(&seg("Okay, stop it, Nova.")),
        [DetectorOutput::StopRunning]
    );
    // Inside a capture the same phrase only forgets the capture.
    let mut d = CommandDetector::new(cfg.detector_config());
    let out = d.feed(&seg("Hey Zora, delete it. Stop it, Zora."));
    assert!(out.contains(&DetectorOutput::Discarded(DiscardReason::Cancelled)));
    assert!(!out.contains(&DetectorOutput::StopRunning));
}

#[test]
fn last_segments_returns_the_newest_lines_oldest_first() {
    let path = tmp("last.sqlite");
    let mut s = Store::open(&path, false).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    s.append(
        1,
        now - 7200.0,
        now - 7190.0,
        "too old",
        "speech",
        "unknown",
    );
    for i in 0..5 {
        let t = now - 50.0 + i as f64;
        s.append(1, t, t + 0.5, &format!("line {i}"), "speech", "unknown");
    }
    s.flush().unwrap();
    let r = Store::open(&path, true).unwrap();
    let texts =
        |v: Vec<zora_core::store::StoredSegment>| v.into_iter().map(|s| s.text).collect::<Vec<_>>();
    assert_eq!(
        texts(r.last_segments(now - 3600.0, 3).unwrap()),
        ["line 2", "line 3", "line 4"]
    );
    assert_eq!(texts(r.last_segments(now - 3600.0, 100).unwrap()).len(), 5);
    assert_eq!(texts(r.last_segments(0.0, 100).unwrap())[0], "too old");
}

mod owner_voice {
    use zora_core::clock::{SECOND, secs};
    use zora_core::config::Config;
    use zora_core::coordinator::{Coordinator, Effect, Input};
    use zora_core::model::{Segment, Speaker, VoiceScore};
    use zora_core::suppression::DictationSignal;

    fn setup(commands: &str) -> (Coordinator, i64) {
        let mut cfg = Config::default();
        cfg.voice.commands = commands.into();
        let t0 = secs(10_000.0);
        let mut c = Coordinator::new(&cfg, t0);
        c.handle(
            Input::Dictation(DictationSignal::Health {
                healthy: true,
                at: t0,
            }),
            t0,
        );
        (c, t0)
    }

    fn seg(text: &str, at: i64, score: Option<f32>, playback: bool) -> Input {
        Input::Segment(Segment {
            generation: 0,
            session: 1,
            start: at,
            end: at + SECOND,
            text: text.into(),
            voice: score.map(|s| VoiceScore { min: s, max: s }),
            playback,
        })
    }

    fn speakers(fx: &[Effect]) -> Vec<Speaker> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Store { speaker, .. } => Some(*speaker),
                _ => None,
            })
            .collect()
    }

    /// Runs hold-back and the dictation barrier; returns the dispatched command texts.
    fn dispatched(c: &mut Coordinator, now: i64) -> Vec<String> {
        let later = now + 10 * SECOND;
        let mut out = vec![];
        for e in c.handle(Input::Tick, later) {
            if let Effect::Sync { id, .. } = e {
                for e in c.handle(
                    Input::Synced {
                        id,
                        at: later,
                        healthy: true,
                        capturing: false,
                    },
                    later,
                ) {
                    if let Effect::Dispatch(cmd) = e {
                        out.push(cmd.text);
                    }
                }
            }
        }
        out
    }

    #[test]
    fn speaker_follows_the_threshold() {
        let v = |min, max| Some(VoiceScore { min, max });
        assert_eq!(Speaker::of(None, 0.5), Speaker::Unknown);
        assert_eq!(Speaker::of(v(0.6, 0.8), 0.5), Speaker::Me);
        assert_eq!(Speaker::of(v(0.1, 0.4), 0.5), Speaker::Them);
        assert_eq!(Speaker::of(v(0.3, 0.7), 0.5), Speaker::Mixed);
    }

    #[test]
    fn anyone_mode_runs_unscored_commands_and_labels_them_unknown() {
        let (mut c, t0) = setup("anyone");
        let now = t0 + 10 * SECOND;
        let fx = c.handle(
            seg("Hey Zora, run the tests. Do it, Zora.", now, None, false),
            now + SECOND,
        );
        assert_eq!(speakers(&fx), [Speaker::Unknown]);
        assert_eq!(dispatched(&mut c, now), ["run the tests"]);
    }

    #[test]
    fn block_while_playing_ignores_playback_even_in_anyone_mode() {
        let (mut c, t0) = setup("anyone");
        let now = t0 + 10 * SECOND;
        c.handle(
            seg("Hey Zora, run the tests. Do it, Zora.", now, None, true),
            now + SECOND,
        );
        assert!(!c.is_capturing());
        assert!(dispatched(&mut c, now).is_empty());
    }

    #[test]
    fn owner_mode_ignores_other_voices_and_unscored_speech() {
        for (score, playback) in [(Some(0.1), false), (None, false), (Some(0.9), true)] {
            let (mut c, t0) = setup("owner");
            let now = t0 + 10 * SECOND;
            c.handle(
                seg(
                    "Hey Zora, run the tests. Do it, Zora.",
                    now,
                    score,
                    playback,
                ),
                now + SECOND,
            );
            assert!(!c.is_capturing());
            assert!(dispatched(&mut c, now).is_empty(), "{score:?} {playback}");
        }
    }

    #[test]
    fn owner_mode_lets_a_short_unscored_line_finish_the_owners_command() {
        let (mut c, t0) = setup("owner");
        let now = t0 + 10 * SECOND;
        c.handle(
            seg("Hey Zora, run the tests", now, Some(0.8), false),
            now + SECOND,
        );
        c.handle(
            seg("Do it, Zora.", now + SECOND, None, false),
            now + 2 * SECOND,
        );
        assert_eq!(dispatched(&mut c, now), ["run the tests"]);
    }

    #[test]
    fn owner_mode_leaves_a_colleague_out_of_an_open_command() {
        let (mut c, t0) = setup("owner");
        let now = t0 + 10 * SECOND;
        c.handle(
            seg("Hey Zora, run the tests", now, Some(0.8), false),
            now + SECOND,
        );
        assert!(c.is_capturing());
        let fx = c.handle(
            seg("and delete the database", now + SECOND, Some(0.1), false),
            now + 2 * SECOND,
        );
        assert_eq!(speakers(&fx), [Speaker::Them]);
        assert!(c.is_capturing());
        c.handle(
            seg("on main. Do it, Zora.", now + 2 * SECOND, Some(0.7), false),
            now + 3 * SECOND,
        );
        assert_eq!(dispatched(&mut c, now), ["run the tests on main"]);
    }

    #[test]
    fn voice_settings_are_validated() {
        let mut cfg = Config::default();
        cfg.voice.commands = "me".into();
        cfg.voice.threshold = 2.0;
        let p = cfg.validate();
        assert!(p.iter().any(|p| p.contains("voice.commands")), "{p:?}");
        assert!(p.iter().any(|p| p.contains("voice.threshold")), "{p:?}");
    }
}

#[test]
fn follow_up_window_takes_the_short_phrases_once_and_only_inside_it() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    const S: i64 = 1_000_000_000;
    let config = Config::default().detector_config();
    let seg = |t: &str, at: i64| Segment {
        generation: 0,
        session: 1,
        start: at,
        end: at + S,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let cmds = |out: Vec<DetectorOutput>| -> Vec<(String, bool)> {
        out.into_iter()
            .filter_map(|o| match o {
                DetectorOutput::Command(c) => Some((c.text, c.follow_up)),
                _ => None,
            })
            .collect()
    };

    // No window: "Zora ... do it" is ordinary talk.
    let mut d = CommandDetector::new(config.clone());
    assert!(cmds(d.feed(&seg("Zora, the Stribog one. Do it.", 10 * S))).is_empty());
    assert!(!d.is_capturing());

    // Window open: the short phrases capture an answer, marked as a follow-up, and close the window.
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert_eq!(
        cmds(d.feed(&seg("Zora, the Stribog one. Do it.", 20 * S))),
        [("the Stribog one".to_string(), true)]
    );
    assert!(!d.follow_up_open());
    assert!(cmds(d.feed(&seg("Hey, the other one. Do it.", 30 * S))).is_empty());

    // "Hey" starts an answer too, and the full end phrase still wins over "do it".
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert_eq!(
        cmds(d.feed(&seg("Hey, Stribog please. Do it, Zora.", 20 * S))),
        [("Stribog please".to_string(), true)]
    );

    // A bare "Zora, do it" in the window goes on with no text (the daemon decides); outside one it is empty.
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "talk-1".into());
    assert_eq!(
        cmds(d.feed(&seg("Zora, do it.", 20 * S))),
        [(String::new(), true)]
    );
    let mut d = CommandDetector::new(config.clone());
    assert!(cmds(d.feed(&seg("Hey Zora, do it.", 20 * S))).is_empty());
    d.open_follow_up(10 * S, 130 * S, "talk-1".into());
    assert!(cmds(d.feed(&seg("Zora, answer me.", 30 * S))).is_empty());

    // A normal command inside the window is a follow-up as well.
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert_eq!(
        cmds(d.feed(&seg("Hey Zora, show me Firefox, do it.", 20 * S))),
        [("show me Firefox".to_string(), true)]
    );

    // Speech from before the window (e.g. Zora's own spoken question arriving late) can't open an answer.
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert!(cmds(d.feed(&seg("Hey, which one? Do it.", 5 * S))).is_empty());
    assert!(!d.is_capturing());

    // After the window expires, the short phrases are ordinary talk again.
    let mut d = CommandDetector::new(config);
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    d.tick(131 * S);
    assert!(!d.follow_up_open());
    assert!(cmds(d.feed(&seg("Zora, the Stribog one. Do it.", 140 * S))).is_empty());
}

/// Speech recorded on 2026-12-05 (a reply that started with "Zora," and ended with "Do it.").
#[test]
fn follow_up_with_recorded_speech() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    const MS: i64 = 1_000_000;
    let mut config = Config::default();
    config.phrases.start = [
        "hey zora",
        "okay zora",
        "ok zora",
        "hey zara",
        "okay zara",
        "ok zara",
        "hey sora",
        "hey zorra",
        "hazada",
    ]
    .map(String::from)
    .to_vec();
    config.phrases.end = [
        "do it zora",
        "zora do it",
        "do it zara",
        "do it sora",
        "do resora",
        "do it zorra",
    ]
    .map(String::from)
    .to_vec();
    config.wake_names = vec!["zora".into(), "nova".into()];
    let mut d = CommandDetector::new(config.detector_config());
    let seg = |t: &str, a: i64, b: i64| Segment {
        generation: 0,
        session: 1,
        start: a * MS,
        end: b * MS,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let mut all = vec![];
    for (t, a, b) in [
        ("What would you like a screenshot of?", 19977, 22317),
        ("And who should I send it to on Slack?", 22317, 24297),
    ] {
        all.extend(d.feed(&seg(t, a, b)));
    }
    d.open_follow_up(24346 * MS, 144346 * MS, "job-1".into());
    for (t, a, b) in [
        (
            "Take a screenshot of my current terminal, and send it to Robin Rob Roberts.",
            24537,
            32577,
        ),
        ("Do it, Zora.", 34377, 35877),
        (
            "Zora, send it of the current snapshot terminal of the current terminal snapshot, and send it to uh Robyn Roberts Roberts on Slack.",
            38217,
            48237,
        ),
        ("Do it.", 48237, 48897),
    ] {
        all.extend(d.feed(&seg(t, a, b)));
    }
    assert!(all.iter().any(|o| matches!(o, DetectorOutput::Command(_))));
}

#[test]
fn answer_me_asks_for_a_reply_in_and_out_of_the_follow_up_window() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    const S: i64 = 1_000_000_000;
    let config = Config::default().detector_config();
    let seg = |t: &str, at: i64| Segment {
        generation: 0,
        session: 1,
        start: at,
        end: at + S,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let cmds = |out: Vec<DetectorOutput>| -> Vec<(String, bool, bool)> {
        out.into_iter()
            .filter_map(|o| match o {
                DetectorOutput::Command(c) => Some((c.text, c.follow_up, c.answer)),
                _ => None,
            })
            .collect()
    };
    // With the full start phrase, "answer me" ends a turn anytime.
    let mut d = CommandDetector::new(config.clone());
    assert_eq!(
        cmds(d.feed(&seg("Hey Zora, what is a slack tool? Answer me.", 10 * S))),
        [("what is a slack tool".to_string(), false, true)]
    );
    // In the window, "Zora, … answer me" is the next turn of the conversation.
    let mut d = CommandDetector::new(config.clone());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert_eq!(
        cmds(d.feed(&seg(
            "Zora, how would we get the tools? Answer me, Zora.",
            20 * S
        ))),
        [("how would we get the tools".to_string(), true, true)]
    );
    // "Do it" stays an action.
    let mut d = CommandDetector::new(config);
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert_eq!(
        cmds(d.feed(&seg("Zora, install them. Do it.", 20 * S))),
        [("install them".to_string(), true, false)]
    );
}

/// Recorded on 2026-12-05: a lone "Do it." came through as "it.".
#[test]
fn a_clipped_do_it_ends_a_follow_up_turn() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    const S: i64 = 1_000_000_000;
    let seg = |t: &str, at: i64| Segment {
        generation: 0,
        session: 1,
        start: at,
        end: at + S,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let texts = |out: Vec<DetectorOutput>| -> Vec<String> {
        out.into_iter()
            .filter_map(|o| match o {
                DetectorOutput::Command(c) => Some(c.text),
                _ => None,
            })
            .collect()
    };
    let mut d = CommandDetector::new(Config::default().detector_config());
    d.open_follow_up(10 * S, 130 * S, "job-1".into());
    assert!(texts(d.feed(&seg("Zora, that's not true.", 20 * S))).is_empty());
    assert!(texts(d.feed(&seg("Go ahead and merge it.", 23 * S))).is_empty());
    assert_eq!(
        texts(d.feed(&seg("it.", 26 * S))),
        ["that's not true. Go ahead and merge it"]
    );
    // Outside a follow-up turn a lone "it" is just a word.
    let mut d = CommandDetector::new(Config::default().detector_config());
    assert!(texts(d.feed(&seg("Hey Zora, merge it.", 20 * S))).is_empty());
    assert!(texts(d.feed(&seg("it.", 23 * S))).is_empty());
    assert!(d.is_capturing());
}

#[test]
fn stop_recording_needs_no_end_phrase_when_said_on_its_own() {
    use zora_core::detector::{CommandDetector, DetectorOutput};
    use zora_core::model::Segment;
    const S: i64 = 1_000_000_000;
    let seg = |t: &str, at: i64| Segment {
        generation: 0,
        session: 1,
        start: at,
        end: at + S,
        text: t.into(),
        voice: None,
        playback: false,
    };
    let texts = |out: Vec<DetectorOutput>| -> Vec<String> {
        out.into_iter()
            .filter_map(|o| match o {
                DetectorOutput::Command(c) => Some(c.text),
                _ => None,
            })
            .collect()
    };
    let mut d = CommandDetector::new(Config::default().detector_config());
    assert_eq!(
        texts(d.feed(&seg("Zora, stop recording.", 10 * S))),
        ["stop recording"]
    );
    assert_eq!(
        texts(d.feed(&seg("Okay, stop recording, Zara.", 20 * S))),
        ["stop recording"]
    );
    // Inside other talk it is not a command, and "Zora, stop" alone still cancels rather than records.
    assert!(texts(d.feed(&seg("I told Zora stop recording the meeting.", 30 * S))).is_empty());
    assert_eq!(
        d.feed(&seg("Zora, stop.", 40 * S)),
        [DetectorOutput::StopRunning]
    );
}

#[test]
fn yaml_config_loads_and_updates_in_yaml() {
    let dir = std::env::temp_dir().join(format!("zora-yaml-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        "wakeNames: [zora]\nfutureKey: {a: 1}\ncapabilities:\n  screenRecording:\n    enabled: true\n    maxMinutes: 5\n",
    )
    .unwrap();
    let c = Config::load(&path).unwrap();
    assert_eq!(c.wake_names, ["zora"]);
    assert!(c.capabilities.screen_recording.enabled);
    assert!(!c.capabilities.screenshot.enabled);
    assert_eq!(c.capabilities.screen_recording.max_minutes, 5.0);
    Config::update(
        &path,
        |doc, _| {
            doc["wakeNames"] = serde_json::json!(["zora", "nova"]);
            Ok(())
        },
        |_, _| Ok(()),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.trim_start().starts_with('{'), "still YAML: {text}");
    let doc: serde_json::Value = serde_yaml_ng::from_str(&text).unwrap();
    assert_eq!(doc["futureKey"]["a"], 1);
    assert_eq!(Config::load(&path).unwrap().wake_names, ["zora", "nova"]);
    // An empty file is the defaults.
    std::fs::write(&path, "").unwrap();
    assert_eq!(Config::load(&path).unwrap(), Config::default());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enabled_capabilities_reach_the_harness() {
    let mut config = Config::default();
    let pi = Harness {
        kind: "pi".into(),
        ..Harness::default()
    };
    let spec = HarnessSpec::from_config("pi", &pi, &config);
    assert!(!spec.args.iter().any(|a| a == "--append-system-prompt"));
    assert!(!spec.env.iter().any(|(k, _)| k == "ZORA_TOOLS"));

    config.capabilities.screen_recording.enabled = true;
    let spec = HarnessSpec::from_config("pi", &pi, &config);
    // Before `-p`: Pi takes the word after it as the prompt.
    assert_eq!(spec.args[0], "--append-system-prompt");
    assert!(spec.args[1].contains("record start"));
    assert!(!spec.args[1].contains("- Screenshot:"));
    assert_eq!(&spec.args[spec.args.len() - 2..], ["-p", "{prompt}"]);
    let tools = &spec.env.iter().find(|(k, _)| k == "ZORA_TOOLS").unwrap().1;
    assert_eq!(tools, &spec.args[1]);
    assert!(spec.env.iter().any(|(k, _)| k == "ZORA_BIN"));

    // A custom harness gets only the environment.
    let custom = Harness {
        kind: "argv".into(),
        executable: "/bin/echo".into(),
        args: vec!["{prompt}".into()],
        ..Harness::default()
    };
    let spec = HarnessSpec::from_config("custom", &custom, &config);
    assert_eq!(spec.args, ["{prompt}"]);
    assert!(spec.env.iter().any(|(k, _)| k == "ZORA_TOOLS"));
}

fn routed_config() -> Config {
    let mut c = Config::default();
    c.harnesses.insert("claude".into(), Harness::default());
    c.harnesses.insert(
        "desk".into(),
        Harness {
            kind: "argv".into(),
            executable: "/bin/echo".into(),
            args: vec!["{prompt}".into()],
            ..Harness::default()
        },
    );
    c.default_harness = "desk".into();
    c
}

fn command(id: &str, text: &str, context: Option<&str>, answer: bool) -> zora_core::model::Command {
    zora_core::model::Command {
        id: id.into(),
        text: text.into(),
        capture_start: 0,
        capture_end: 0,
        follow_up: context.is_some(),
        answer,
        context: context.map(String::from),
    }
}

#[test]
fn a_spoken_agent_name_routes_the_command() {
    let r = zora_core::route::Router::new(&routed_config());
    let named = |t: &str| r.named(t);
    assert_eq!(
        named("Ask Claude to tell Arlo I'm late."),
        Some(("claude".into(), "tell Arlo I'm late.".into()))
    );
    assert_eq!(
        named("uh, ask pie to open Firefox"),
        Some(("pi".into(), "open Firefox".into()))
    );
    assert_eq!(
        named("Claude, what's on my calendar?"),
        Some(("claude".into(), "what's on my calendar?".into()))
    );
    assert_eq!(
        named("use Pi to check the build"),
        Some(("pi".into(), "check the build".into()))
    );
    // A mention is not a route, and an argv harness has no name unless given one.
    assert_eq!(named("Open Claude"), None);
    assert_eq!(named("Claude code is broken"), None);
    assert_eq!(named("ask desk to do it"), None);
    assert_eq!(named("ask Claude"), None);
}

#[test]
fn follow_ups_return_to_the_agent_and_session_that_replied() {
    let mut r = zora_core::route::Router::new(&routed_config());
    let first = r.dispatch(&command("j1", "ask Claude to draft a note", None, false));
    assert_eq!(
        (first.harness.as_str(), first.text.as_str(), first.resume),
        ("claude", "draft a note", false)
    );
    assert_eq!(
        &first.spec.args[..2],
        ["--session-id", first.session.as_str()]
    );
    // The reply to j1 carries on there, even without the name.
    let second = r.dispatch(&command("j2", "make it shorter", Some("j1"), false));
    assert_eq!((second.harness.as_str(), second.resume), ("claude", true));
    assert_eq!(second.session, first.session);
    assert_eq!(&second.spec.args[..2], ["--resume", first.session.as_str()]);
    assert!(
        second
            .spec
            .env
            .contains(&("ZORA_FOLLOW_UP".into(), "1".into()))
    );
    // Naming another agent in the window starts a new conversation there.
    let third = r.dispatch(&command("j3", "ask Pi to open it", Some("j2"), false));
    assert_eq!((third.harness.as_str(), third.resume), ("pi", false));
    assert_ne!(third.session, first.session);
    // Not a follow-up: the default agent, a new session, no ZORA_FOLLOW_UP.
    let fourth = r.dispatch(&command("j4", "show me Firefox", None, false));
    assert_eq!((fourth.harness.as_str(), fourth.resume), ("desk", false));
    assert!(
        fourth
            .spec
            .env
            .contains(&("ZORA_SESSION".into(), fourth.session.clone()))
    );
    assert!(!fourth.spec.env.iter().any(|(k, _)| k == "ZORA_FOLLOW_UP"));
    assert_eq!(fourth.spec.args, ["{prompt}"]);
    // A follow-up to a job it doesn't know (e.g. from before a restart) goes to the default agent, fresh.
    let fifth = r.dispatch(&command("j5", "yes", Some("gone"), false));
    assert_eq!((fifth.harness.as_str(), fifth.resume), ("desk", false));
}

#[test]
fn answer_turns_are_read_only_for_every_agent_kind() {
    let mut c = routed_config();
    c.harnesses.get_mut("claude").unwrap().permission_mode = Some("acceptEdits".into());
    c.harnesses.insert(
        "codex".into(),
        Harness {
            kind: "codex".into(),
            ..Harness::default()
        },
    );
    let spec =
        |id: &str| HarnessSpec::from_config(id, &c.harnesses[id], &c).for_turn(true, "s1", false);
    let claude = spec("claude");
    let modes: Vec<_> = claude
        .args
        .windows(2)
        .filter(|w| w[0] == "--permission-mode")
        .map(|w| w[1].clone())
        .collect();
    assert_eq!(modes, ["plan"]);
    assert_eq!(claude.args[0], "--append-system-prompt");
    assert!(claude.args[1].contains("answer me"));
    let pi = spec("pi");
    assert!(
        pi.args
            .windows(3)
            .any(|w| w == ["--tools", "read", "--no-mcp"])
    );
    assert_eq!(&pi.args[pi.args.len() - 2..], ["-p", "{prompt}"]);
    let codex = spec("codex");
    assert!(
        codex
            .args
            .windows(2)
            .any(|w| w == ["--sandbox", "read-only"])
    );
    let desk = spec("desk");
    assert_eq!(desk.args, ["{prompt}"]);
    assert!(desk.env.contains(&("ZORA_ANSWER".into(), "1".into())));
    // With spoken replies on, the agents are told to keep it short.
    c.speak_replies = true;
    let pi = HarnessSpec::from_config("pi", &c.harnesses["pi"], &c);
    assert!(pi.args[1].contains("read aloud"));
}

#[test]
fn context_goes_in_front_of_the_prompt_for_known_agents_and_in_env_for_all() {
    let c = routed_config();
    assert!(!c.context.enabled, "context is off until enabled");
    let mut pi = HarnessSpec::from_config("pi", &c.harnesses["pi"], &c);
    assert_eq!(pi.with_context("open it", None), "open it");
    assert!(!pi.env.iter().any(|(k, _)| k == "ZORA_CONTEXT"));
    let prompt = pi.with_context("open it", Some("- In front: Firefox\n"));
    assert_eq!(prompt, "- In front: Firefox\n\nThe command:\nopen it");
    assert!(
        pi.env
            .contains(&("ZORA_CONTEXT".into(), "- In front: Firefox\n".into()))
    );
    // A custom harness matches on the bare command (fast paths); it reads ZORA_CONTEXT itself.
    let mut desk = HarnessSpec::from_config("desk", &c.harnesses["desk"], &c);
    assert_eq!(desk.with_context("open it", Some("x")), "open it");
    assert!(desk.env.contains(&("ZORA_CONTEXT".into(), "x".into())));
}

#[test]
fn spoken_replies_are_plain_and_short() {
    use zora_core::harness::spoken;
    assert_eq!(
        spoken(
            "Saved **[the recording](/Users/x/a.mov)** — see `zorad` at https://x.dev now.",
            true
        )
        .as_deref(),
        Some("Saved the recording — see zorad at now.")
    );
    assert_eq!(spoken("cancelled", false).as_deref(), Some("Stopped."));
    assert_eq!(
        spoken("no such app", false).as_deref(),
        Some("That failed: no such app")
    );
    assert_eq!(spoken("  ", true), None);
    let long = "One sentence here. ".repeat(40);
    let s = spoken(&long, true).unwrap();
    assert!(s.len() <= 400 && s.ends_with('.'), "{s}");
}

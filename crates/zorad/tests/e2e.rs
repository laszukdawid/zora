//! End-to-end tests against the real `zorad` binary with the scripted reference plugin.

use serde_json::{Value, json};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use zora_core::store::Store;

const ZORAD: &str = env!("CARGO_BIN_EXE_zorad");
const PLUGIN: &str = env!("CARGO_BIN_EXE_zora-script-plugin");

struct Env {
    home: PathBuf,
}

impl Env {
    fn new() -> Env {
        let home = std::env::temp_dir().join(format!("zora-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join("ws")).unwrap();
        Env { home }
    }

    fn db(&self) -> PathBuf {
        if cfg!(windows) {
            self.home.join("AppData/Local/Zora/zora.sqlite")
        } else if cfg!(target_os = "macos") {
            self.home
                .join("Library/Application Support/Zora/zora.sqlite")
        } else {
            self.home.join(".local/state/zora/zora.sqlite")
        }
    }

    /// `zorad` with this test's home (and on Windows its profile folders).
    fn cmd(&self) -> Command {
        let mut c = Command::new(ZORAD);
        c.env("HOME", &self.home).env_remove("XDG_STATE_HOME");
        #[cfg(windows)]
        c.env("USERPROFILE", &self.home)
            .env("APPDATA", self.home.join("AppData/Roaming"))
            .env("LOCALAPPDATA", self.home.join("AppData/Local"));
        c
    }

    fn config(&self, steps: Value, harness: Script) -> PathBuf {
        self.config_with(steps, harness, json!({}))
    }

    fn config_with(&self, steps: Value, harness: Script, extra_plugin: Value) -> PathBuf {
        let mut plugin_cfg =
            json!({"capabilities": ["transcript", "dictation", "notify"], "steps": steps});
        if let (Some(p), Some(e)) = (plugin_cfg.as_object_mut(), extra_plugin.as_object()) {
            p.extend(e.clone());
        }
        let (executable, args) = harness.command();
        let cfg = json!({
            "capture": {"holdBackSeconds": 0.3},
            "dictation": {"monitor": "plugin"},
            "defaultHarness": "sh",
            "harnesses": {"sh": {"type": "argv", "workspace": self.home.join("ws"), "executable": executable,
                                 "args": args}},
            "notifications": {"log": ["*"], "script": ["*"]},
            "plugins": {"script": {"command": [PLUGIN], "config": plugin_cfg}}
        });
        let path = self.home.join("config.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
        path
    }

    fn start(&self, config: &Path) -> Child {
        self.start_with(config, &[])
    }

    fn start_daemon(&self, config: &Path) -> Daemon {
        Daemon::new(self.start(config))
    }

    fn start_daemon_with(&self, config: &Path, vars: &[(&str, &str)]) -> Daemon {
        Daemon::new(self.start_with(config, vars))
    }

    fn gate(&self, name: &str) -> PathBuf {
        self.home.join(format!("gate-{name}"))
    }

    fn release(&self, name: &str) {
        std::fs::write(self.gate(name), b"").unwrap();
    }

    fn start_with(&self, config: &Path, vars: &[(&str, &str)]) -> Child {
        let mut c = self.cmd();
        c.envs(vars.iter().copied());
        c.args(["run", "--config"])
            .arg(config)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        sys::own_group(&mut c);
        c.spawn().unwrap()
    }

    fn commands(&self) -> Vec<(String, String, String, Option<String>)> {
        Store::open(&self.db(), true)
            .map(|s| s.commands_since(0.0))
            .unwrap_or_default()
    }

    fn jobs(&self) -> Vec<zora_core::store::JobRecord> {
        Store::open(&self.db(), true)
            .and_then(|s| s.non_final_jobs())
            .unwrap_or_default()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn wait_for<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// A harness job: a shell script on Unix; on Windows the arguments of `zora-test-harness` (src/bin/test_harness.rs).
struct Script {
    sh: String,
    win: Vec<String>,
}

fn sh(script: &str, win: &[&str]) -> Script {
    Script {
        sh: script.into(),
        win: win.iter().map(|s| s.to_string()).collect(),
    }
}

impl Script {
    /// The harness `executable` and `args`; the prompt is the script's `$1`, and the helper's last argument.
    fn command(self) -> (String, Vec<String>) {
        if cfg!(windows) {
            let mut args = self.win;
            args.push("{prompt}".into());
            (env!("CARGO_BIN_EXE_zora-test-harness").into(), args)
        } else {
            let args = ["-c", &self.sh, "zora", "{prompt}"].map(String::from);
            ("/bin/sh".into(), args.to_vec())
        }
    }
}

#[cfg(unix)]
mod sys {
    pub fn alive(pid: i32) -> bool {
        // SAFETY: existence check only.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    pub fn kill(pid: i32) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    pub fn own_group(_cmd: &mut std::process::Command) {}

    /// SIGTERM.
    pub fn stop(pid: u32) {
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }

    pub fn describe(s: std::process::ExitStatus) -> String {
        use std::os::unix::process::ExitStatusExt;
        format!("code={:?} signal={:?}", s.code(), s.signal())
    }

    /// What `zorad jobs cancel` does to a guard: creates its cancel marker.
    pub fn request_cancel(_name: &str, marker: &std::path::Path) {
        std::fs::write(marker, b"").unwrap();
    }
}

#[cfg(windows)]
mod sys {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Console::{
        AllocConsole, CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, GetExitCodeProcess, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
    };

    pub fn alive(pid: i32) -> bool {
        // SAFETY: plain query on a handle closed below.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE as u32
        }
    }

    pub fn kill(pid: i32) {
        // SAFETY: terminate a process by pid; the handle is closed below.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }

    unsafe extern "system" fn ignore_break(event: u32) -> i32 {
        (event == CTRL_BREAK_EVENT) as i32
    }

    /// zorad gets its own console process group, so Ctrl+Break reaches it and not the test runner.
    pub fn own_group(cmd: &mut std::process::Command) {
        static CONSOLE: std::sync::Once = std::sync::Once::new();
        // SAFETY: AllocConsole fails harmlessly when a console exists; the handler only returns a value.
        CONSOLE.call_once(|| unsafe {
            AllocConsole();
            SetConsoleCtrlHandler(Some(ignore_break), 1);
        });
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    /// Ctrl+Break, the Windows counterpart of SIGTERM for a console program.
    pub fn stop(pid: u32) {
        // SAFETY: no pointers involved.
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
    }

    pub fn describe(s: std::process::ExitStatus) -> String {
        format!("code={:?}", s.code())
    }

    /// What `zorad jobs cancel` does to a guard: sets its named cancel event.
    pub fn request_cancel(name: &str, _marker: &std::path::Path) {
        use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
        let wide: Vec<u16> = format!("Local\\zora-cancel-{name}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: NUL-terminated name; the handle is checked and closed.
        unsafe {
            let h = OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr());
            assert!(!h.is_null(), "no cancel event for {name}");
            SetEvent(h);
            CloseHandle(h);
        }
    }
}

use sys::alive;

/// A running `zorad` whose stderr is drained live so tests can synchronize on plugin/core state
/// instead of sleeping for fixed durations.
struct Daemon {
    child: Child,
    log: Arc<(Mutex<String>, Condvar)>,
    reader: Option<std::thread::JoinHandle<()>>,
    stopped: bool,
}

impl Daemon {
    fn new(mut child: Child) -> Daemon {
        let log = Arc::new((Mutex::new(String::new()), Condvar::new()));
        let stderr = child.stderr.take().expect("stderr piped");
        let log_bg = log.clone();
        let reader = std::thread::spawn(move || {
            let mut r = std::io::BufReader::new(stderr);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let (m, cv) = &*log_bg;
                m.lock().unwrap().push_str(&line);
                cv.notify_all();
                line.clear();
            }
        });
        Daemon {
            child,
            log,
            reader: Some(reader),
            stopped: false,
        }
    }

    fn wait_log(&self, needle: &str, limit: Duration) {
        self.wait_log_count(needle, 1, limit);
    }

    fn wait_log_count(&self, needle: &str, count: usize, limit: Duration) {
        let (m, cv) = &*self.log;
        let deadline = Instant::now() + limit;
        let mut guard = m.lock().unwrap();
        while guard.matches(needle).count() < count {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for {count}x {needle:?} in stderr:\n{guard}");
            };
            let (g, res) = cv.wait_timeout(guard, rem).unwrap();
            guard = g;
            if res.timed_out() && guard.matches(needle).count() < count {
                panic!("timed out waiting for {count}x {needle:?} in stderr:\n{guard}");
            }
        }
    }

    fn stop(mut self) -> (Option<i32>, String) {
        self.stopped = true;
        sys::stop(self.child.id());
        let status = wait_for(Duration::from_secs(15), || {
            self.child.try_wait().ok().flatten()
        });
        if status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        let err = self.log.0.lock().unwrap().clone();
        (status.and_then(|s| s.code()), err)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn term_and_collect(mut child: Child) -> (Option<i32>, String) {
    sys::stop(child.id());
    let status = wait_for(Duration::from_secs(15), || child.try_wait().ok().flatten());
    if status.is_none() {
        let _ = child.kill();
    }
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    // Keep the raw outcome in the log so an intermittent failure can be told apart (timeout vs signal vs code).
    match status {
        None => err.push_str("\n[test] zorad did not exit within 15 s after SIGTERM; killed\n"),
        Some(s) => err.push_str(&format!("\n[test] zorad exit: {}\n", sys::describe(s))),
    }
    (status.and_then(|s| s.code()), err)
}

#[test]
fn spoken_command_runs_and_service_stops_cleanly() {
    let env = Env::new();
    // Coverage starts at the first healthy heartbeat; speak after it plus pad + 1 s.
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 800}]),
        sh("echo \"ran: $1\"", &["ran"]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (code, err) = term_and_collect(child);
    let (_, text, _, summary) = done.unwrap_or_else(|| {
        panic!(
            "no successful command; commands: {:?}; stderr:\n{err}",
            env.commands()
        )
    });
    assert_eq!(text, "say hi");
    assert_eq!(summary.as_deref(), Some("ran: say hi"));
    assert_eq!(code, Some(0), "stderr:\n{err}");
    assert!(
        err.contains("notify kind=jobSucceeded"),
        "notification not delivered to plugin; stderr:\n{err}"
    );
    assert!(
        !err.contains("say hi"),
        "transcript text leaked into logs:\n{err}"
    );
}

/// Zora.app starts zorad with only the system folders; an agent the login shell puts on `PATH` is still found.
#[cfg(unix)]
#[test]
fn an_agent_on_the_login_shells_path_is_found() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let bin = env.home.join("agent-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let agent = bin.join("my-agent");
    std::fs::write(&agent, "#!/bin/sh\necho \"ran: $1\"\n").unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        env.home.join(".profile"),
        // The background job keeps the shell's stdout open after it prints PATH.
        "PATH=\"$HOME/agent-bin:$PATH\"; export PATH; sleep 15 &\n",
    )
    .unwrap();
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 800}]),
        sh("", &[]),
    );
    let mut c: Value = read_json(&cfg);
    c["harnesses"]["sh"]["executable"] = json!("my-agent");
    c["harnesses"]["sh"]["args"] = json!(["{prompt}"]);
    std::fs::write(&cfg, serde_json::to_vec_pretty(&c).unwrap()).unwrap();
    let child = env.start_with(&cfg, &[("SHELL", "/bin/sh"), ("PATH", "/usr/bin:/bin")]);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "succeeded" || c.2 == "failed")
    });
    let (_, err) = term_and_collect(child);
    let (_, _, state, summary) =
        done.unwrap_or_else(|| panic!("no finished command; stderr:\n{err}"));
    assert_eq!(state, "succeeded", "summary: {summary:?}; stderr:\n{err}");
    assert_eq!(summary.as_deref(), Some("ran: say hi"));
}

impl Env {
    fn zorad(&self, args: &[&str]) {
        let ok = self
            .cmd()
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "zorad {args:?} failed");
    }
}

#[test]
fn nothing_is_heard_while_paused_and_resume_listens_again() {
    let env = Env::new();
    env.zorad(&["pause"]);
    let g_secret = env.gate("secret").display().to_string();
    let g_hi = env.gate("hi").display().to_string();
    let cfg = env.config(
        json!([
            {"waitFile": g_secret, "say": "Hey Zora, secret. Do it, Zora.", "durMs": 300, "tag": "secret"},
            {"waitFile": g_hi, "delayMs": 2500, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 300}
        ]),
        sh("echo \"ran: $1\"", &["ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=false", Duration::from_secs(15));
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.release("secret");
    daemon.wait_log("step=secret", Duration::from_secs(15));
    env.zorad(&["resume"]);
    daemon.wait_log("listening=true", Duration::from_secs(15));
    env.release("hi");
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    assert!(
        err.contains("listening=false") && err.contains("listening=true"),
        "plugin was not told about the pause; stderr:\n{err}"
    );
    let commands = env.commands();
    assert!(
        done.is_some(),
        "no command after resume; {commands:?}; stderr:\n{err}"
    );
    assert_eq!(
        commands.len(),
        1,
        "a command heard while paused ran: {commands:?}"
    );
    assert_eq!(commands[0].1, "say hi");
    let mut s = Store::open(&env.db(), true).unwrap();
    assert!(
        s.segments_since(0.0)
            .iter()
            .all(|x| !x.text.contains("secret")),
        "speech heard while paused was stored"
    );
}

#[test]
fn dictated_command_never_runs() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 2500, "began": true},
            {"delayMs": 300, "say": "Hey Zora delete it. Do it Zora.", "durMs": 200},
            {"delayMs": 300, "ended": true, "tag": "done"}
        ]),
        sh("echo ran", &["print", "ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("step=done", Duration::from_secs(15));
    let stored = wait_for(Duration::from_secs(10), || {
        let mut s = Store::open(&env.db(), true).ok()?;
        let segs = s.segments_since(0.0);
        (!segs.is_empty()).then_some(segs)
    });
    let (_, err) = daemon.stop();
    assert!(
        env.commands().is_empty(),
        "a dictated command was recorded; stderr:\n{err}"
    );
    let segs = stored.unwrap_or_else(|| panic!("segment was never stored; stderr:\n{err}"));
    assert_eq!(
        segs.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(),
        ["dictation"]
    );
}

fn stubborn_job(pidfile: &Path) -> Script {
    // The leader spawns a TERM-ignoring descendant that records its own pid, then waits.
    let path = pidfile.display().to_string();
    sh(
        &format!(
            "(trap '' TERM; exec >/dev/null 2>&1; sh -c 'echo $PPID' > {path}; exec sleep 120) & trap '' TERM; sleep 120"
        ),
        &["stubborn", &path],
    )
}

#[test]
fn sigkill_of_core_mid_job_kills_the_job_and_restart_recovers() {
    let env = Env::new();
    let pidfile = env.home.join("descendant.pid");
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora long job. Do it Zora.", "durMs": 800}]),
        stubborn_job(&pidfile),
    );
    let mut child = env.start(&cfg);
    let pid: i32 = wait_for(Duration::from_secs(20), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    })
    .expect("job never started");
    assert!(alive(pid));
    child.kill().unwrap(); // SIGKILL the core
    let _ = child.wait();
    // The guard sees liveness EOF and reaps the group (TERM, 5 s grace, KILL).
    assert!(
        wait_for(Duration::from_secs(12), || (!alive(pid)).then_some(())).is_some(),
        "descendant {pid} survived the core"
    );

    let restarted = env.start(&env.config(json!([]), sh("echo ok", &["print", "ok"])));
    let recovered = wait_for(Duration::from_secs(15), || {
        env.jobs().is_empty().then_some(())
    });
    let (_, err) = term_and_collect(restarted);
    assert!(
        recovered.is_some(),
        "jobs not recovered: {:?}\n{err}",
        env.jobs()
    );
    assert!(
        env.commands().iter().any(|c| c.2 == "interrupted"),
        "{:?}",
        env.commands()
    );
}

#[test]
fn guard_killed_mid_job_is_cleaned_by_the_core() {
    let env = Env::new();
    let pidfile = env.home.join("descendant.pid");
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora long job. Do it Zora.", "durMs": 800}]),
        stubborn_job(&pidfile),
    );
    let child = env.start(&cfg);
    let pid: i32 = wait_for(Duration::from_secs(20), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    })
    .expect("job never started");
    let guard = wait_for(Duration::from_secs(5), || env.jobs().first()?.guard_pid)
        .expect("guard not recorded") as i32;
    sys::kill(guard);
    assert!(
        wait_for(Duration::from_secs(12), || (!alive(pid)).then_some(())).is_some(),
        "descendant survived its guard"
    );
    let failed = wait_for(Duration::from_secs(5), || {
        env.commands().into_iter().find(|c| c.2 == "failed")
    });
    let (_, err) = term_and_collect(child);
    assert!(failed.is_some(), "{:?}\n{err}", env.commands());
}

#[test]
fn protocol_violation_restarts_the_plugin() {
    let env = Env::new();
    let cfg = env.config(
        json!([{"delayMs": 200, "raw": "{not json"}]),
        sh("echo ok", &["print", "ok"]),
    );
    let daemon = env.start_daemon(&cfg);
    // Restarted at least once with a new generation (1 s backoff).
    daemon.wait_log_count("failed: malformed message", 2, Duration::from_secs(15));
    let (code, err) = daemon.stop();
    assert!(err.contains("malformed message"), "{err}");
    assert!(
        err.matches("failed: malformed message").count() >= 2,
        "{err}"
    );
    assert_eq!(code, Some(0));
    assert!(
        !err.contains("not json"),
        "raw frame leaked into logs:\n{err}"
    );
}

#[test]
fn dictation_already_running_at_connect_is_suppressed() {
    let env = Env::new();
    let cfg = env.config_with(
        json!([
            {"delayMs": 2500, "say": "Hey Zora delete it. Do it Zora.", "durMs": 500},
            {"delayMs": 100, "quietEnd": true, "tag": "done"}
        ]),
        sh("echo ran", &["print", "ran"]),
        json!({"capturingAtStart": true}),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("step=done", Duration::from_secs(15));
    let stored = wait_for(Duration::from_secs(10), || {
        let mut s = Store::open(&env.db(), true).ok()?;
        let segs = s.segments_since(0.0);
        segs.iter()
            .any(|x| x.text.contains("delete it"))
            .then_some(segs)
    });
    let (_, err) = daemon.stop();
    assert!(stored.is_some(), "segment was never stored:\n{err}");
    assert!(
        env.commands().is_empty(),
        "command ran during a dictation that predates the connection:\n{err}"
    );
}

#[test]
fn sequence_gap_drops_the_connection() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 500, "skipSeq": true},
            {"delayMs": 200, "say": "Hey Zora x. Do it Zora.", "durMs": 300}
        ]),
        sh("echo ran", &["print", "ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("sequence violation", Duration::from_secs(15));
    let (_, err) = daemon.stop();
    assert!(err.contains("sequence violation"), "{err}");
    assert!(env.commands().is_empty(), "{err}");
}

/// Unix only: nothing in a Windows job can leave it (no breakaway), so no process can escape holding the pipe.
#[cfg(unix)]
#[test]
fn escaped_pipe_holder_does_not_block_the_job() {
    let env = Env::new();
    let pidfile = env.home.join("escaped.pid");
    // A child in a new session keeps stdout open after the job's group is gone.
    let script = format!(
        "perl -e 'use POSIX; if (fork == 0) {{ POSIX::setsid(); open(F, \">{}\"); print F $$; close F; sleep 60; exit }} print \"hi\\n\"'",
        pidfile.display()
    );
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora go. Do it Zora.", "durMs": 500}]),
        sh(&script, &[]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    if let Some(pid) = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    {
        sys::kill(pid);
    }
    let (_, err) = term_and_collect(child);
    let done = done.unwrap_or_else(|| panic!("job blocked by an escaped pipe holder:\n{err}"));
    assert_eq!(done.3.as_deref(), Some("hi"));
}

#[test]
fn ambiguous_job_from_an_earlier_boot_is_cleared() {
    let env = Env::new();
    {
        let mut s = Store::open(&env.db(), false).unwrap();
        s.record_command("old", "x", "sh", "queued");
        s.set_job_owner("old", "some-earlier-boot", 1, 1, 999_999, 1)
            .unwrap();
        s.set_status("old", "ambiguous");
    }
    let child = env.start(&env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora go. Do it Zora.", "durMs": 500}]),
        sh("echo ok", &["print", "ok"]),
    ));
    let ran = wait_for(Duration::from_secs(15), || {
        env.commands()
            .into_iter()
            .find(|c| c.0 != "old" && c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    assert!(ran.is_some(), "admission stayed closed:\n{err}");
    assert!(
        env.commands()
            .iter()
            .any(|c| c.0 == "old" && c.2 == "interrupted")
    );
}

#[test]
fn dictation_survives_a_monitor_health_flap() {
    let env = Env::new();
    let cfg = env.config_with(
        json!([
            {"delayMs": 2500, "healthNow": false},
            {"delayMs": 500, "healthNow": true},
            {"delayMs": 2500, "say": "Hey Zora delete it. Do it Zora.", "durMs": 500},
            {"delayMs": 100, "quietEnd": true, "tag": "done"}
        ]),
        sh("echo ran", &["print", "ran"]),
        json!({"capturingAtStart": true}),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("step=done", Duration::from_secs(15));
    let stored = wait_for(Duration::from_secs(10), || {
        let mut s = Store::open(&env.db(), true).ok()?;
        let segs = s.segments_since(0.0);
        segs.iter()
            .any(|x| x.text.contains("delete it"))
            .then_some(segs)
    });
    let (_, err) = daemon.stop();
    assert!(stored.is_some(), "segment was never stored:\n{err}");
    assert!(
        env.commands().is_empty(),
        "dictated command ran after a health flap:\n{err}"
    );
}

#[test]
fn shutdown_reaps_plugin_process_group() {
    let env = Env::new();
    let pidfile = env.home.join("plugin-child.pid");
    let cfg = env.config_with(
        json!([{"delayMs": 200, "spawnStubborn": pidfile.display().to_string()}]),
        sh("echo ok", &["print", "ok"]),
        json!({"lingerAfterStop": true}),
    );
    let child = env.start(&cfg);
    let pid: i32 = wait_for(Duration::from_secs(10), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    })
    .expect("plugin child not started");
    let (code, err) = term_and_collect(child);
    let gone = wait_for(Duration::from_secs(2), || (!alive(pid)).then_some(()));
    if gone.is_none() {
        sys::kill(pid);
    }
    assert!(
        gone.is_some(),
        "plugin descendant {pid} outlived zorad:\n{err}"
    );
    assert_eq!(code, Some(0), "{err}");
}

/// Children are reaped by zorad, not the kernel, even when zorad inherits SIGCHLD ignored: only an unreaped
/// leader keeps a group id from being reused, so the plugin's group is still cleaned up.
#[cfg(unix)]
#[test]
fn shutdown_reaps_plugin_process_group_with_sigchld_ignored() {
    use std::os::unix::process::CommandExt;
    let env = Env::new();
    let pidfile = env.home.join("plugin-child.pid");
    let cfg = env.config_with(
        json!([{"delayMs": 200, "spawnStubborn": pidfile.display().to_string()}]),
        sh("echo ok", &["print", "ok"]),
        json!({"lingerAfterStop": true}),
    );
    let mut c = env.cmd();
    c.args(["run", "--config"])
        .arg(&cfg)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: only an async-signal-safe call between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let child = c.spawn().unwrap();
    let pid: i32 = wait_for(Duration::from_secs(10), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    })
    .expect("plugin child not started");
    let (code, err) = term_and_collect(child);
    let gone = wait_for(Duration::from_secs(2), || (!alive(pid)).then_some(()));
    if gone.is_none() {
        sys::kill(pid);
    }
    assert!(
        gone.is_some(),
        "plugin descendant {pid} outlived zorad:\n{err}"
    );
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn shutdown_during_negotiation_reaps_plugin_group() {
    let env = Env::new();
    let pidfile = env.home.join("negotiating-child.pid");
    let cfg = env.config_with(
        json!([]),
        sh("echo ok", &["print", "ok"]),
        json!({"spawnBeforeReady": pidfile.display().to_string(), "withholdReady": true}),
    );
    let child = env.start(&cfg);
    let pid: i32 = wait_for(Duration::from_secs(10), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    })
    .expect("plugin child not started");
    let (_, err) = term_and_collect(child);
    let gone = wait_for(Duration::from_secs(2), || (!alive(pid)).then_some(()));
    if gone.is_none() {
        sys::kill(pid);
    }
    assert!(
        gone.is_some(),
        "negotiating plugin's descendant outlived zorad:\n{err}"
    );
}

#[test]
fn output_that_expands_past_the_frame_limit_still_finishes() {
    let env = Env::new();
    // 64 KiB of NUL on each stream: JSON escaping expands it sixfold.
    let script = "perl -e 'print \"\\0\" x 65536; print STDERR \"\\0\" x 65536'";
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora noisy. Do it Zora.", "durMs": 500}]),
        sh(script, &["noisy"]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "succeeded" || c.2 == "failed")
    });
    let (_, err) = term_and_collect(child);
    assert!(
        done.is_some(),
        "job never finished: {:?}\n{err}",
        env.commands()
    );
}

#[test]
fn shutdown_is_prompt_while_the_store_is_stalled() {
    let env = Env::new();
    let steps: Vec<Value> = (0..300).map(|i| json!({"delayMs": if i == 0 { 1500 } else { 5 }, "say": format!("filler sentence number {i}"), "durMs": 100})).collect();
    let cfg = env.config(json!(steps), sh("echo ok", &["print", "ok"]));
    let child = env.start(&cfg);
    // Hold the database write lock while the plugin floods transcript segments.
    let db = env.db();
    let blocker = wait_for(Duration::from_secs(10), || {
        let c = rusqlite::Connection::open(&db).ok()?;
        c.execute_batch("BEGIN EXCLUSIVE").ok()?;
        Some(c)
    })
    .expect("could not lock the store");
    std::thread::sleep(Duration::from_secs(4));
    let started = Instant::now();
    let (code, err) = term_and_collect(child);
    let took = started.elapsed();
    drop(blocker);
    assert!(
        took < Duration::from_secs(14),
        "shutdown took {took:?} behind a stalled store:\n{err}"
    );
    assert_eq!(
        code,
        Some(1),
        "a failed final flush must be a failed exit:\n{err}"
    );
}

#[test]
fn a_name_added_while_running_works_without_restart() {
    let env = Env::new();
    let gate = env.gate("say").display().to_string();
    let cfg = env.config(
        json!([{"waitFile": gate, "delayMs": 2500, "say": "Hey Jarvis, say hi. Do it, Jarvis.", "durMs": 800}]),
        sh("echo \"ran: $1\"", &["ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true", Duration::from_secs(15));
    let out = env
        .cmd()
        .args(["names", "add", "Jarvis", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    daemon.wait_log("config reloaded", Duration::from_secs(15));
    env.release("say");
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    assert!(err.contains("config reloaded"), "{err}");
    assert_eq!(done.map(|c| c.1).as_deref(), Some("say hi"), "{err}");
}

#[test]
fn live_text_notifies_listening_before_the_sentence_is_final() {
    let env = Env::new();
    let cfg = env.config(
        json!([{"delayMs": 3500, "partial": "Hey Nova"}, {"delayMs": 1500, "say": "Hey Nova, say hi. Do it, Nova.", "durMs": 800}]),
        sh("echo ran", &["print", "ran"]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    assert!(done.is_some(), "{err}");
    // Exactly one "listening" notification, and it reached the plugin.
    assert_eq!(
        err.matches("notify kind=captureStarted").count(),
        1,
        "{err}"
    );
}

#[test]
fn stop_it_by_voice_cancels_the_running_job() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, long job. Do it, Zora.", "durMs": 500},
            {"delayMs": 3000, "say": "Stop it, Zora.", "durMs": 500}
        ]),
        sh("sleep 60; echo finished", &["sleep", "60", "finished"]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "failed" || c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    let done = done.unwrap_or_else(|| panic!("job not stopped:\n{err}"));
    assert_eq!(
        (done.2.as_str(), done.3.as_deref()),
        ("failed", Some("cancelled")),
        "{err}"
    );
    assert!(err.contains("stop requested by voice"), "{err}");
}

#[test]
fn jobs_cancel_stops_the_harness_gracefully_and_records_it() {
    let env = Env::new();
    let marker = env.home.join("stopped");
    let ready = env.home.join("ready");
    let m = marker.display().to_string();
    let r = ready.display().to_string();
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, long job. Do it, Zora.", "durMs": 500}]),
        sh(
            &format!("trap 'echo stopped > {m}; exit 0' TERM; echo ready > {r}; sleep 60 & wait"),
            &["graceful", &m],
        ),
    );
    let child = env.start(&cfg);
    let id = wait_for(Duration::from_secs(20), || {
        let j = env.jobs().into_iter().next()?;
        (j.status == "running").then_some(j.id)
    });
    // Wait until the harness has installed its signal handler.
    if cfg!(unix) {
        assert!(
            wait_for(Duration::from_secs(10), || ready.exists().then_some(())).is_some(),
            "harness never signalled readiness"
        );
    } else {
        std::thread::sleep(Duration::from_millis(1500));
    }
    let out = id
        .as_ref()
        .map(|id| env.cmd().args(["jobs", "cancel", id]).output().unwrap());
    let done = wait_for(Duration::from_secs(15), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "failed" || c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    let out = out.unwrap_or_else(|| panic!("job never ran:\n{err}"));
    assert!(
        out.status.success(),
        "{}\n{err}",
        String::from_utf8_lossy(&out.stderr)
    );
    let done = done.unwrap_or_else(|| panic!("job not stopped:\n{err}"));
    assert_eq!(
        (done.2.as_str(), done.3.as_deref()),
        ("failed", Some("cancelled")),
        "{err}"
    );
    // TERM (Ctrl+Break on Windows) reached the harness before anything was killed.
    assert!(marker.exists(), "the harness never saw TERM:\n{err}");
}

#[test]
fn a_new_project_folder_applies_without_restart() {
    let env = Env::new();
    let gate = env.gate("say").display().to_string();
    let cfg = env.config(
        json!([{"waitFile": gate, "delayMs": 2500, "say": "Hey Zora, where. Do it, Zora.", "durMs": 800}]),
        sh("pwd", &["pwd"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true", Duration::from_secs(15));
    let other = env.home.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let change = json!({"workspace": other}).to_string();
    let out = env
        .cmd()
        .args(["settings", "set", &change, "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    daemon.wait_log("config reloaded", Duration::from_secs(15));
    env.release("say");
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    let summary = done.and_then(|c| c.3).unwrap_or_default();
    let ran_in = std::fs::canonicalize(summary.trim()).unwrap_or_default();
    assert_eq!(ran_in, std::fs::canonicalize(&other).unwrap(), "{err}");
}

#[test]
fn a_custom_agent_chosen_in_settings_applies_without_restart() {
    let env = Env::new();
    let gate = env.gate("say").display().to_string();
    let cfg = env.config(
        json!([{"waitFile": gate, "delayMs": 2500, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 800}]),
        sh("echo old", &["print", "old"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true", Duration::from_secs(15));
    let (exe, args) = sh("echo \"ran: $1\"", &["ran"]).command();
    // The settings place the prompt themselves when the command leaves it out.
    let args: Vec<String> = args.into_iter().filter(|a| a != "{prompt}").collect();
    let line = zora_core::config::join_command(&[vec![exe], args].concat());
    let change = json!({"harness": "custom", "customCommand": line}).to_string();
    let out = env
        .cmd()
        .args(["settings", "set", &change, "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    daemon.wait_log("config reloaded", Duration::from_secs(15));
    env.release("say");
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    let summary = done.and_then(|c| c.3).unwrap_or_default();
    assert!(summary.starts_with("ran: "), "{summary:?}\n{err}");
}

#[test]
fn speech_from_the_pause_that_arrives_after_resume_is_dropped() {
    let env = Env::new();
    env.zorad(&["pause"]);
    let gate = env.gate("resumed").display().to_string();
    let cfg = env.config(
        json!([
            // Spoken 5 s ago (while paused), delivered right after resume.
            {"waitFile": gate, "say": "Hey Zora, secret. Do it, Zora.", "durMs": 300, "agoMs": 5000},
            {"delayMs": 2500, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 300}
        ]),
        sh("echo \"ran: $1\"", &["ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.zorad(&["resume"]);
    daemon.wait_log("listening=true", Duration::from_secs(15));
    env.release("resumed");
    let done = wait_for(Duration::from_secs(20), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    let commands = env.commands();
    assert!(
        done.is_some(),
        "no command after resume; {commands:?}; stderr:\n{err}"
    );
    assert_eq!(commands.len(), 1, "speech from the pause ran: {commands:?}");
    assert_eq!(commands[0].1, "say hi");
}

impl Env {
    /// `zorad settings set <change>` on `cfg`: exit code and stderr.
    fn settings_set(&self, cfg: &Path, change: Value) -> (Option<i32>, String) {
        let out = self
            .cmd()
            .args(["settings", "set", &change.to_string(), "--config"])
            .arg(cfg)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn settings_set_changes_only_the_requested_keys() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("true", &["print", "ok"]));
    let mut doc = read_json(&cfg);
    doc["futureKey"] = json!({"from": "a newer zorad"});
    std::fs::write(&cfg, serde_json::to_vec(&doc).unwrap()).unwrap();
    let (code, err) = env.settings_set(&cfg, json!({"wakeNames": ["Zora", "Jarvis"]}));
    assert_eq!(code, Some(0), "{err}");
    let after = read_json(&cfg);
    assert_eq!(after["wakeNames"], json!(["zora", "jarvis"]));
    doc["wakeNames"] = after["wakeNames"].clone();
    assert_eq!(after, doc, "keys other than wakeNames changed");
}

#[test]
fn a_settings_change_based_on_stale_values_is_refused() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("true", &["print", "ok"]));
    let before = std::fs::read(&cfg).unwrap();
    let (code, err) = env.settings_set(
        &cfg,
        json!({"wakeNames": ["zora", "jarvis"], "expect": {"wakeNames": ["zora"]}}),
    );
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("wakeNames changed"), "{err}");
    assert_eq!(
        std::fs::read(&cfg).unwrap(),
        before,
        "a refused change wrote"
    );
    // The values actually loaded go through.
    let (code, err) = env.settings_set(
        &cfg,
        json!({"wakeNames": ["zora", "jarvis"], "expect": {"wakeNames": ["zora", "nova"]}}),
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(read_json(&cfg)["wakeNames"], json!(["zora", "jarvis"]));
}

#[test]
fn concurrent_config_writers_do_not_lose_changes() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("true", &["print", "ok"]));
    let names: Vec<String> = (0..8)
        .map(|i| format!("name{}", "abcdefgh".as_bytes()[i] as char))
        .collect();
    let children: Vec<Child> = names
        .iter()
        .map(|n| {
            env.cmd()
                .args(["names", "add", n, "--config"])
                .arg(&cfg)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    let have = read_json(&cfg)["wakeNames"].clone();
    for n in &names {
        assert!(
            have.as_array().unwrap().contains(&json!(n)),
            "{n} lost: {have}"
        );
    }
}

#[test]
fn first_run_default_config_never_replaces_a_concurrent_change() {
    let env = Env::new();
    let cfg = env.home.join("fresh").join("config.json");
    for round in 0..3 {
        let _ = std::fs::remove_file(&cfg);
        // Readers that create the default file race writers that add names.
        let children: Vec<(Option<String>, Child)> = (0..8)
            .map(|i| {
                let name = (i % 2 == 0).then(|| format!("round{round}name{i}"));
                let mut c = env.cmd();
                match &name {
                    Some(n) => c.args(["names", "add", n.as_str()]),
                    None => c.args(["settings"]),
                };
                let child = c
                    .arg("--config")
                    .arg(&cfg)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                (name, child)
            })
            .collect();
        let mut names = vec![];
        for (n, mut c) in children {
            assert!(c.wait().unwrap().success());
            names.extend(n);
        }
        let have = read_json(&cfg)["wakeNames"].clone();
        for n in &names {
            assert!(
                have.as_array().unwrap().contains(&json!(n)),
                "{n} lost: {have}"
            );
        }
    }
}

#[test]
fn a_workspace_edit_for_another_harness_is_refused() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("true", &["print", "ok"]));
    let before = std::fs::read(&cfg).unwrap();
    let ws = env.home.join("ws").display().to_string();
    // Loaded while "claude" was the default; the file's default is now "sh".
    let (code, err) = env.settings_set(
        &cfg,
        json!({"workspace": ws, "expect": {"harness": "claude", "workspace": ws}}),
    );
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("harness"), "{err}");
    assert_eq!(std::fs::read(&cfg).unwrap(), before);
    let (code, err) = env.settings_set(
        &cfg,
        json!({"workspace": ws, "expect": {"harness": "sh", "workspace": ws}}),
    );
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn live_text_from_before_a_pause_does_not_notify_after_resume() {
    let env = Env::new();
    let gate = env.gate("partial").display().to_string();
    let cfg = env.config(
        // Tagged with epoch 1 (before the pause), delivered after the resume (epoch 3).
        json!([{"waitFile": gate, "partial": "Hey Nova", "epoch": 1, "tag": "sent_partial"}]),
        sh("echo ran", &["print", "ran"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true epoch=1", Duration::from_secs(15));
    env.zorad(&["pause"]);
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.zorad(&["resume"]);
    daemon.wait_log("listening=true epoch=3", Duration::from_secs(15));
    env.release("partial");
    daemon.wait_log("step=sent_partial", Duration::from_secs(15));
    let (_, err) = daemon.stop();
    assert!(err.contains("listening=true epoch=3"), "{err}");
    assert!(err.contains("pause confirmed=true"), "{err}");
    assert!(!err.contains("notify kind=captureStarted"), "{err}");
}

#[test]
fn a_plugin_without_pause_support_is_stopped_while_paused_and_restarted_on_resume() {
    let env = Env::new();
    let gate = env.gate("say").display().to_string();
    let cfg = env.config_with(
        // Each connection replays the script: the first is stopped before the gate opens, the restarted one speaks
        // once its dictation coverage window (pad 1 s + 1 s) has elapsed past start_ns (3.2 s - 0.8 s = 2.4 s).
        json!([{"waitFile": gate, "delayMs": 3200, "say": "Hey Zora, say hi. Do it, Zora.", "durMs": 800}]),
        sh("echo \"ran: $1\"", &["ran"]),
        json!({"listeningCapability": false}),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true epoch=1 ", Duration::from_secs(15));
    env.zorad(&["pause"]);
    daemon.wait_log(
        "plugin script can't confirm its microphone is off",
        Duration::from_secs(15),
    );
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.zorad(&["resume"]);
    daemon.wait_log_count("listening=true epoch=1 ", 2, Duration::from_secs(15));
    env.release("say");
    let done = wait_for(Duration::from_secs(25), || {
        env.commands().into_iter().find(|c| c.2 == "succeeded")
    });
    let (_, err) = daemon.stop();
    assert!(
        err.contains("plugin script can't confirm its microphone is off"),
        "{err}"
    );
    assert_eq!(err.matches("listening=true epoch=1 ").count(), 2, "{err}");
    assert!(!err.contains("listening=false"), "{err}");
    assert_eq!(done.map(|c| c.1).as_deref(), Some("say hi"), "{err}");
}

/// Asserts that the needles appear in `err` in this order.
fn in_order(err: &str, needles: &[&str]) {
    let mut from = 0;
    for n in needles {
        match err[from..].find(n) {
            Some(i) => from += i + n.len(),
            None => panic!("{n:?} missing or out of order in:\n{err}"),
        }
    }
}

#[test]
fn a_late_confirmation_clears_pause_not_confirmed() {
    let env = Env::new();
    // Confirms after the 5 s report but before the 8 s stop deadline.
    let cfg = env.config_with(
        json!([]),
        sh("true", &["print", "ok"]),
        json!({"confirmDelayMs": 6500}),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true epoch=1 ", Duration::from_secs(15));
    env.zorad(&["pause"]);
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.zorad(&["resume"]);
    daemon.wait_log("listening=true epoch=3 ", Duration::from_secs(15));
    let (_, err) = daemon.stop();
    in_order(
        &err,
        &[
            "pause confirmed=false",
            "late mic epoch=2",
            "pause confirmed=true",
            // The same connection carries on: a restarted one would start again at epoch 1.
            "listening=true epoch=3 ",
        ],
    );
    assert_eq!(
        err.matches("did not confirm its microphone is off").count(),
        1,
        "{err}"
    );
    assert_eq!(err.matches("listening=true epoch=1 ").count(), 1, "{err}");
}

#[test]
fn a_microphone_reopened_while_paused_unconfirms_the_pause() {
    let env = Env::new();
    let gate = env.gate("reopen").display().to_string();
    let cfg = env.config(
        json!([{"waitFile": gate, "mic": true}]),
        sh("true", &["print", "ok"]),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true epoch=1 ", Duration::from_secs(15));
    env.zorad(&["pause"]);
    daemon.wait_log("pause confirmed=true", Duration::from_secs(15));
    env.release("reopen");
    // Confirmed, reopened (reported at once), then closed again when the plugin is stopped and reaped.
    daemon.wait_log_count("pause confirmed=true", 2, Duration::from_secs(15));
    let (_, err) = daemon.stop();
    in_order(
        &err,
        &[
            "pause confirmed=true",
            "plugin script opened its microphone while paused",
            "pause confirmed=false",
            "pause confirmed=true",
        ],
    );
}

#[test]
fn a_plugin_that_never_confirms_a_pause_is_stopped_and_reported() {
    let env = Env::new();
    let cfg = env.config_with(
        json!([]),
        sh("true", &["print", "ok"]),
        json!({"confirmPause": false}),
    );
    let daemon = env.start_daemon(&cfg);
    daemon.wait_log("listening=true epoch=1 ", Duration::from_secs(15));
    env.zorad(&["pause"]);
    // Reported at 5 s; stopped on the plugin's own 8 s deadline, and the verified reap confirms the pause.
    daemon.wait_log("pause confirmed=true", Duration::from_secs(20));
    env.zorad(&["resume"]);
    daemon.wait_log_count("listening=true epoch=1 ", 2, Duration::from_secs(15));
    let (_, err) = daemon.stop();
    in_order(
        &err,
        &[
            "plugin script did not confirm its microphone is off",
            "pause confirmed=false",
            "pause confirmed=true",
        ],
    );
    // Stopped, started again on resume.
    assert_eq!(err.matches("listening=true epoch=1 ").count(), 2, "{err}");
}

#[test]
fn an_invalid_config_exits_with_ex_config_and_settings_lists_the_problem() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("true", &["print", "ok"]));
    std::fs::remove_dir_all(env.home.join("ws")).unwrap();
    let mut child = env.start(&cfg);
    let status = wait_for(Duration::from_secs(10), || child.try_wait().ok().flatten());
    assert_eq!(status.and_then(|s| s.code()), Some(78));
    let out = env
        .cmd()
        .args(["settings", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["problems"][0].as_str().unwrap().contains("workspace"),
        "{v}"
    );
    assert_eq!(v["locale"], "en-US");
    assert!(v["dictationBundleIDs"].is_array());
    // A dry run needs no project folder, and checking for one doesn't save the flag.
    let before = std::fs::read(&cfg).unwrap();
    let out = env
        .cmd()
        .args(["settings", "--dry-run", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["problems"], json!([]), "{v}");
    assert_eq!(std::fs::read(&cfg).unwrap(), before);
}

/// `zorad __guard` driven directly, as the core drives it.
struct DirectGuard {
    child: Child,
    to: std::process::ChildStdin,
    from: std::sync::mpsc::Receiver<Value>,
    name: String,
    marker: PathBuf,
}

impl DirectGuard {
    /// Starts a guard for a harness that creates `started` and then, with `wait`, keeps running.
    fn start(env: &Env, started: &Path, wait: bool, pause_ms: Option<u64>) -> DirectGuard {
        use std::io::{BufRead, BufReader, Write};
        let argv: Vec<String> = if cfg!(windows) {
            let mode = if wait { "touch-wait" } else { "touch" };
            vec![
                env!("CARGO_BIN_EXE_zora-test-harness").into(),
                mode.into(),
                started.display().to_string(),
            ]
        } else {
            let then = if wait { "; sleep 30" } else { "" };
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("echo started > {}{then}", started.display()),
            ]
        };
        let mut cmd = Command::new(ZORAD);
        cmd.arg("__guard")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(ms) = pause_ms {
            cmd.env("ZORA_TEST_PAUSE_BEFORE_RELEASE_MS", ms.to_string());
        }
        let mut child = cmd.spawn().unwrap();
        let mut to = child.stdin.take().unwrap();
        let (tx, from) = std::sync::mpsc::channel::<Value>();
        let lines = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in lines.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap_or(Value::Null));
            }
        });
        let name = uuid::Uuid::new_v4().to_string();
        let marker = env.home.join("cancel").join(&name);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        let spec = json!({"t": "spec", "argv": argv, "cwd": env.home.join("ws"),
                          "env": std::env::vars().collect::<Vec<_>>(), "capture_limit": 4096,
                          "kill_grace_ms": 1000, "name": name, "cancel_marker": marker});
        writeln!(to, "{spec}").unwrap();
        let registered = from.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(registered["t"], "registered", "{registered}");
        DirectGuard {
            child,
            to,
            from,
            name,
            marker,
        }
    }

    fn go(&mut self) {
        use std::io::Write;
        writeln!(self.to, "{}", json!({"t": "go"})).unwrap();
    }

    fn cancel(&self) {
        sys::request_cancel(&self.name, &self.marker);
    }

    /// Every message until `cleaned`.
    fn finish(mut self) -> Vec<Value> {
        let mut seen = vec![];
        while let Ok(m) = self.from.recv_timeout(Duration::from_secs(20)) {
            let done = m["t"] == "cleaned";
            seen.push(m);
            if done {
                break;
            }
        }
        let _ = self.child.wait();
        seen
    }
}

fn count(seen: &[Value], t: &str) -> usize {
    seen.iter().filter(|m| m["t"] == t).count()
}

#[test]
fn a_job_cancelled_before_go_never_starts() {
    let env = Env::new();
    let started = env.home.join("started");
    let mut g = DirectGuard::start(&env, &started, false, None);
    g.cancel();
    g.go();
    let seen = g.finish();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !started.exists(),
        "the harness ran after a cancel: {seen:?}"
    );
    assert_eq!(count(&seen, "exited"), 1, "{seen:?}");
    assert!(
        seen.iter()
            .any(|m| m["t"] == "exited" && m["cancelled"] == true),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|m| m["t"] == "cleaned" && m["ok"] == true),
        "{seen:?}"
    );
}

#[test]
fn a_cancel_racing_the_release_has_one_outcome() {
    let env = Env::new();
    let started = env.home.join("started");
    // The guard checks for a cancel, then pauses before releasing; the cancel lands in that pause.
    let mut g = DirectGuard::start(&env, &started, true, Some(1500));
    let t0 = Instant::now();
    g.go();
    std::thread::sleep(Duration::from_millis(500));
    g.cancel();
    let seen = g.finish();
    // Released, then stopped by the guard itself: one exit, recorded cancelled, group gone, well before the
    // harness's 30 s.
    assert_eq!(count(&seen, "exited"), 1, "{seen:?}");
    assert!(
        seen.iter()
            .any(|m| m["t"] == "exited" && m["cancelled"] == true),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|m| m["t"] == "cleaned" && m["ok"] == true),
        "{seen:?}"
    );
    assert_eq!(count(&seen, "cancelling"), 1, "{seen:?}");
    assert!(t0.elapsed() < Duration::from_secs(15), "{seen:?}");
}

#[test]
fn clear_and_recovery_remove_cancel_markers() {
    let env = Env::new();
    let dir = env.db().parent().unwrap().join("cancel");
    {
        let mut s = Store::open(&env.db(), false).unwrap();
        s.record_command("old", "x", "sh", "queued");
        s.set_job_owner("old", "some-earlier-boot", 1, 1, 999_999, 1)
            .unwrap();
        s.record_command("stuck", "y", "sh", "queued");
        s.set_status("stuck", "ambiguous");
    }
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // As `zorad jobs cancel` makes the folder (os.rs OWNER_FILE).
    std::fs::write(
        dir.join(".zora-cancel-markers"),
        b"zora cancel markers v1\n",
    )
    .unwrap();
    let orphan = uuid::Uuid::new_v4().to_string();
    for id in ["old", "stuck", &orphan, "notes"] {
        std::fs::write(dir.join(id), b"").unwrap();
    }
    env.zorad(&["jobs", "clear", "stuck"]);
    assert!(!dir.join("stuck").exists(), "jobs clear left its marker");
    let child = env.start(&env.config(json!([]), sh("echo ok", &["print", "ok"])));
    // Orphans are pruned on Unix only (Windows keeps no marker files).
    let recovered = wait_for(Duration::from_secs(15), || {
        (!dir.join("old").exists() && (cfg!(windows) || !dir.join(&orphan).exists())).then_some(())
    });
    let (_, err) = term_and_collect(child);
    assert!(recovered.is_some(), "markers left after recovery:\n{err}");
    assert!(dir.join("notes").exists(), "an unrelated file was pruned");
}

#[test]
fn jobs_cancel_ends_a_job_whose_guard_stopped_reacting() {
    let env = Env::new();
    let pidfile = env.home.join("descendant.pid");
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, long job. Do it, Zora.", "durMs": 500}]),
        stubborn_job(&pidfile),
    );
    let child = env.start_with(&cfg, &[("ZORA_TEST_STALL_GUARD", "1")]);
    let pid: Option<i32> = wait_for(Duration::from_secs(20), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    });
    let id = env.jobs().first().map(|j| j.id.clone());
    let cancelled = id.as_ref().map(|id| {
        env.cmd()
            .args(["jobs", "cancel", id])
            .output()
            .unwrap()
            .status
            .success()
    });
    let t0 = Instant::now();
    // The core sees the request itself, gives the guard its bounded time, then kills it and cleans up.
    let done = wait_for(Duration::from_secs(60), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "failed" || c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    assert_eq!(cancelled, Some(true), "{err}");
    let pid = pid.unwrap_or_else(|| panic!("job never started:\n{err}"));
    let done = done.unwrap_or_else(|| panic!("job never ended: {:?}\n{err}", env.commands()));
    assert_eq!(
        (done.2.as_str(), done.3.as_deref()),
        ("failed", Some("cancelled")),
        "{err}"
    );
    assert!(t0.elapsed() < Duration::from_secs(60), "{err}");
    assert!(!alive(pid), "descendant {pid} survived:\n{err}");
    assert!(env.jobs().is_empty(), "{:?}\n{err}", env.jobs());
}

#[test]
fn stop_it_during_ownership_registration_never_runs_the_job() {
    let env = Env::new();
    let started = env.home.join("started");
    let s = started.display().to_string();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, long job. Do it, Zora.", "durMs": 500},
            {"delayMs": 2000, "say": "Stop it, Zora.", "durMs": 500}
        ]),
        sh(&format!("echo started > {s}"), &["touch", &s]),
    );
    // The core holds the job between its ownership write and Go; "stop it" lands there.
    let child = env.start_with(&cfg, &[("ZORA_TEST_PAUSE_AFTER_OWNER_MS", "5000")]);
    let done = wait_for(Duration::from_secs(25), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "failed" || c.2 == "succeeded")
    });
    let (_, err) = term_and_collect(child);
    let done = done.unwrap_or_else(|| panic!("job never ended:\n{err}"));
    assert_eq!(
        (done.2.as_str(), done.3.as_deref()),
        ("failed", Some("cancelled")),
        "{err}"
    );
    assert!(!started.exists(), "the harness ran:\n{err}");
}

/// A finished job opens the follow-up window: "Zora, … Do it." carries on, and the harness learns it through
/// `ZORA_FOLLOW_UP`; "…, answer me" also sets `ZORA_ANSWER`.
#[cfg(unix)]
#[test]
fn the_next_turn_needs_only_the_short_phrases() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, open the dashboard. Do it, Zora.", "durMs": 800},
            {"delayMs": 5000, "say": "Zora, the first one.", "durMs": 800},
            {"delayMs": 300, "say": "Do it.", "durMs": 400},
            {"delayMs": 5000, "say": "Zora, why that one? Answer me.", "durMs": 800}
        ]),
        sh(
            "if [ \"$ZORA_ANSWER\" = 1 ]; then echo \"answer: $1\"; elif [ \"$ZORA_FOLLOW_UP\" = 1 ]; then echo \"follow: $1\"; else echo 'Which one?'; fi",
            &[],
        ),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(30), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "succeeded" && c.3.as_deref().is_some_and(|s| s.starts_with("answer")))
    });
    let (_, err) = term_and_collect(child);
    let summaries: Vec<_> = env.commands().into_iter().filter_map(|c| c.3).collect();
    assert!(
        done.is_some(),
        "no answer turn; commands: {:?}; stderr:\n{err}",
        env.commands()
    );
    assert_eq!(
        summaries,
        [
            "Which one?",
            "follow: the first one",
            "answer: why that one"
        ]
    );
}

#[cfg(unix)]
#[test]
fn ask_by_name_routes_and_the_follow_up_returns_to_that_agent() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, ask helper to list the files. Do it, Zora.", "durMs": 800},
            {"delayMs": 5000, "say": "Zora, and the hidden ones.", "durMs": 800},
            {"delayMs": 300, "say": "Do it.", "durMs": 400},
            {"delayMs": 9000, "say": "Hey Zora, open the dashboard. Do it, Zora.", "durMs": 800}
        ]),
        sh("echo \"default: $1\"", &[]),
    );
    // A second agent, called "helper", that reports its session and whether it continues one.
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    doc["harnesses"]["helper"] = json!({"type": "argv", "workspace": env.home.join("ws"), "executable": "/bin/sh",
        "args": ["-c", "echo \"helper ${ZORA_FOLLOW_UP:-0} $ZORA_SESSION: $1\"", "zora", "{prompt}"],
        "names": ["helper"]});
    // A short window, so the last command comes after it and goes to the default agent again.
    doc["capture"]["followUpSeconds"] = json!(6);
    std::fs::write(&cfg, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(40), || {
        env.commands()
            .into_iter()
            .find(|c| c.3.as_deref().is_some_and(|s| s.starts_with("default")))
    });
    let (_, err) = term_and_collect(child);
    assert!(
        done.is_some(),
        "commands: {:?}; stderr:\n{err}",
        env.commands()
    );
    let summaries: Vec<String> = env.commands().into_iter().filter_map(|c| c.3).collect();
    assert_eq!(summaries.len(), 3, "{summaries:?}");
    let first: Vec<&str> = summaries[0].splitn(3, ' ').collect();
    let second: Vec<&str> = summaries[1].splitn(3, ' ').collect();
    assert_eq!((first[0], first[1], first[2]), ("helper", "0", first[2]));
    assert!(first[2].ends_with(": list the files"), "{summaries:?}");
    // Same agent, same session, now continued.
    assert_eq!((second[0], second[1]), ("helper", "1"), "{summaries:?}");
    assert_eq!(
        first[2].split(':').next(),
        second[2].split(':').next(),
        "{summaries:?}"
    );
    assert_eq!(summaries[2], "default: open the dashboard");
}

/// A stand-in for `zora-platform` that can only speak: appends what it's given to `<script>.txt`, taking `seconds`.
#[cfg(unix)]
fn fake_say(env: &Env, seconds: f64) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let script = env.home.join("say.sh");
    let said = env.home.join("say.sh.txt");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = info ] && exec echo '{{\"commands\": [\"say\"]}}'\n[ \"$1\" = say ] || exit 1\n\
             cat >> \"$0.txt\"\necho >> \"$0.txt\"\nexec sleep {seconds}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, said)
}

/// Screenshots, recordings and the window list work with any `zora-platform` that keeps to docs/protocol.md.
#[cfg(unix)]
#[test]
fn capture_and_windows_come_from_the_platform_program() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let program = env.home.join("platform.sh");
    let videos = env.home.join("videos");
    let write = |body: &str| {
        let info = json!({"commands": ["windows", "screenshot", "record"], "recordingExt": "vid", "recordingDir": videos});
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncase \"$1\" in\ninfo) echo '{info}';;\n{body}\n*) exit 1;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let cfg = env.config(json!([]), sh("true", &[]));
    edit_config(&cfg, |doc| {
        doc["context"] = json!({"enabled": true});
        doc["capabilities"] = json!({
            "screenshot": {"enabled": true, "dir": env.home.join("shots")},
            "screenRecording": {"enabled": true},
        });
    });
    let run = |args: &[&str]| {
        let out = env
            .cmd()
            .env("ZORA_PLATFORM", &program)
            .env("ZORA_CONFIG", &cfg)
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success(), text)
    };

    write(
        "windows) echo '[{\"app\": \"foot\", \"title\": \"vim\"}, {\"app\": \"firefox\"}]';;\n\
         screenshot) echo png > \"$2\";;\n\
         record) trap 'echo \"$3 s\" > \"$2\"; exit 0' INT; echo started; while :; do sleep 0.1; done;;",
    );
    let (ok, shot) = run(&["screenshot"]);
    assert!(ok, "{shot}");
    assert!(shot.ends_with(".png"), "{shot}");
    let mode = std::fs::metadata(&shot).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let (ok, started) = run(&["record", "start"]);
    assert!(ok, "{started}");
    assert!(!run(&["record", "start"]).0, "one recording at a time");
    let (_, context) = run(&["context"]);
    assert!(context.contains("In front: foot — \"vim\""), "{context}");
    assert!(context.contains("Also on screen: firefox"), "{context}");
    assert!(
        context.contains("A screen recording is running"),
        "{context}"
    );
    let (ok, video) = run(&["record", "stop"]);
    assert!(ok, "{video}");
    assert!(
        video.starts_with(videos.to_str().unwrap()) && video.ends_with(".vid"),
        "{video}"
    );
    assert_eq!(std::fs::read_to_string(&video).unwrap(), "1800 s\n");
    assert_eq!(run(&["record", "status"]).1, "not recording");

    // A recorder that ends without `started` gives its reason and leaves no file.
    std::fs::remove_file(&video).unwrap();
    write("record) echo 'no camera' >&2; exit 1;;");
    let (ok, why) = run(&["record", "start"]);
    assert!(!ok && why.contains("no camera"), "{why}");
    assert_eq!(std::fs::read_dir(&videos).unwrap().count(), 0);
}

#[cfg(unix)]
fn edit_config(cfg: &Path, f: impl FnOnce(&mut Value)) {
    let mut doc: Value = serde_json::from_slice(&std::fs::read(cfg).unwrap()).unwrap();
    f(&mut doc);
    std::fs::write(cfg, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
}

/// "Show me Firefox" runs in the desktop lane while a worker holds the workspace; a command the helper doesn't
/// know goes on to the worker.
#[cfg(unix)]
#[test]
fn the_desktop_lane_answers_while_a_worker_runs() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, clean up my inbox. Do it, Zora.", "durMs": 800},
            {"delayMs": 2500, "say": "Hey Zora, show me Firefox. Do it, Zora.", "durMs": 800}
        ]),
        sh("sleep 8; echo \"worker: $1\"", &[]),
    );
    edit_config(&cfg, |doc| {
        doc["desktopLane"] = json!({"command": ["/bin/sh", "-c",
            "case \"$1\" in *[Ff]irefox*) echo 'Firefox in front';; *) exit 3;; esac", "zora", "{prompt}"]});
    });
    let child = env.start(&cfg);
    let shown = wait_for(Duration::from_secs(30), || {
        let rows = env.commands();
        rows.iter()
            .find(|c| c.3.as_deref() == Some("Firefox in front"))
            .map(|_| rows.clone())
    });
    let (_, err) = term_and_collect(child);
    let rows = shown.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    let worker = rows
        .iter()
        .find(|c| !c.0.is_empty() && !c.0.starts_with("desk-") && c.1 == "clean up my inbox")
        .unwrap_or_else(|| panic!("no worker job: {rows:?}"));
    assert!(
        matches!(worker.2.as_str(), "queued" | "starting" | "running"),
        "the worker should still be running when Firefox came up: {rows:?}"
    );
    let passed = rows
        .iter()
        .filter(|c| c.0.starts_with("desk-") && c.2 == "passed")
        .count();
    assert_eq!(
        passed, 1,
        "the inbox command went past the desktop helper once: {rows:?}"
    );
    assert!(err.contains("desktop passed id="), "{err}");
}

/// "Zora, status." is answered from the jobs, without a job of its own; what the microphone hears while Zora
/// speaks is dropped.
#[cfg(unix)]
#[test]
fn status_is_answered_without_a_model_and_zoras_own_voice_is_ignored() {
    let env = Env::new();
    let (say, said) = fake_say(&env, 2.5);
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, review the code. Do it, Zora.", "durMs": 800},
            // Wait past the 1.5s hold-back + 2.5s fake_say ack ("First light.") + 1s echo tail.
            {"delayMs": 6000, "say": "Zora, status.", "durMs": 600},
            // Heard while Zora answers: its own voice, not a command.
            {"delayMs": 1500, "say": "Hey Zora, open the dashboard. Do it, Zora.", "durMs": 500}
        ]),
        sh("sleep 14; echo reviewed", &[]),
    );
    edit_config(&cfg, |doc| doc["speakReplies"] = json!(true));
    let daemon = env.start_daemon_with(&cfg, &[("ZORA_PLATFORM", say.to_str().unwrap())]);
    let answered = wait_for(Duration::from_secs(30), || {
        std::fs::read_to_string(&said)
            .ok()
            .filter(|s| s.contains("has been on"))
    });
    daemon.wait_log("own voice dropped", Duration::from_secs(15));
    let (_, err) = daemon.stop();
    let text = answered.unwrap_or_else(|| panic!("nothing said; stderr:\n{err}"));
    assert!(
        text.contains("has been on \"review the code\" for"),
        "{text}"
    );
    let rows = env.commands();
    assert_eq!(rows.len(), 1, "status and the echo made no jobs: {rows:?}");
    assert!(err.contains("own voice dropped"), "{err}");
}

/// The handoff from the design: a review runs on one agent, the person talks a message through with Zora, the
/// review finishes meanwhile, and "ask helper to draft that, do it" starts exactly one new job, carrying the
/// wording the person heard, instead of resuming the review.
#[cfg(unix)]
#[test]
fn do_it_hands_over_what_was_heard_and_never_resumes_the_finished_review() {
    let env = Env::new();
    let (say, said) = fake_say(&env, 0.2);
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, ask helper to review PR 74. Do it, Zora.", "durMs": 800},
            // Wait past the 1.5s hold-back + ack ("Helper takes the watch.") + 1s echo tail.
            {"delayMs": 3500, "say": "Hey Zora, what should I tell Anna? Answer me.", "durMs": 800},
            {"delayMs": 7000, "say": "Zora, ask helper to draft that in Slack.", "durMs": 800},
            {"delayMs": 300, "say": "Do it.", "durMs": 400}
        ]),
        sh("echo \"default: $1\"", &[]),
    );
    edit_config(&cfg, |doc| {
        doc["speakReplies"] = json!(true);
        doc["talk"] = json!({"enabled": true, "harness": "talker"});
        doc["harnesses"]["talker"] = json!({"type": "argv", "workspace": env.home.join("ws"), "executable": "/bin/sh",
            "args": ["-c", "case \"$1\" in *'tell Anna'*) echo 'Tell Anna the fix is merged.';; *) echo 'What question?';; esac",
                     "zora", "{prompt}"]});
        // The review takes a while; each job writes down what it was told (a custom harness gets the context in
        // ZORA_CONTEXT) and asked.
        doc["harnesses"]["helper"] = json!({"type": "argv", "workspace": env.home.join("ws"), "executable": "/bin/sh",
            "args": ["-c", "printf '%s\\n%s' \"$ZORA_CONTEXT\" \"$1\" > \"$HOME/prompt-$ZORA_SESSION.txt\"; case \"$1\" in *review*) sleep 5;; esac; \
                      echo \"helper ${ZORA_FOLLOW_UP:-0} $ZORA_SESSION\"", "zora", "{prompt}"],
            "names": ["helper"]});
    });
    let child = env.start_with(&cfg, &[("ZORA_PLATFORM", say.to_str().unwrap())]);
    let done = wait_for(Duration::from_secs(40), || {
        let helpers: Vec<_> = env
            .commands()
            .into_iter()
            .filter(|c| c.3.as_deref().is_some_and(|s| s.starts_with("helper")))
            .collect();
        let spoken = std::fs::read_to_string(&said).unwrap_or_default();
        (helpers.len() == 2 && spoken.contains("Helper takes the watch.")).then_some(helpers)
    });
    let (_, err) = term_and_collect(child);
    let helpers = done.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    let spoken = std::fs::read_to_string(&said).unwrap_or_default();
    assert!(spoken.contains("Tell Anna the fix is merged."), "{spoken}");
    assert!(spoken.contains("Helper takes the watch."), "{spoken}");
    let parse = |s: &str| {
        let p: Vec<String> = s.split(' ').map(String::from).collect();
        (p[1].clone(), p[2].clone())
    };
    let (review_follow, review_session) = parse(helpers[0].3.as_deref().unwrap());
    let (draft_follow, draft_session) = parse(helpers[1].3.as_deref().unwrap());
    assert_eq!(review_follow, "0");
    assert_eq!(
        draft_follow, "0",
        "the draft must not continue the review: {helpers:?}"
    );
    assert_ne!(review_session, draft_session, "{helpers:?}");
    let brief =
        std::fs::read_to_string(env.home.join(format!("prompt-{draft_session}.txt"))).unwrap();
    assert!(
        brief.contains("Person: what should I tell Anna\n"),
        "{brief}"
    );
    assert!(
        brief.contains("Zora: Tell Anna the fix is merged."),
        "{brief}"
    );
    assert!(brief.ends_with("draft that in Slack"), "{brief}");
    assert!(!err.contains("resume=true"), "{err}");
}

/// Talking a message through and handing it over without naming an agent: the command passes the desktop helper
/// and carries the conversation with the proposal pinned; a bare "Zora, do it" afterwards hands over the proposal
/// itself.
#[cfg(unix)]
#[test]
fn an_unnamed_handoff_passes_the_desktop_helper_and_a_bare_do_it_commits_the_proposal() {
    let env = Env::new();
    let (say, said) = fake_say(&env, 0.2);
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, what should I tell Anna? Answer me.", "durMs": 800},
            {"delayMs": 5000, "say": "Zora, draft that in Slack. Do it.", "durMs": 800},
            {"delayMs": 5000, "say": "Zora, do it.", "durMs": 500}
        ]),
        sh(
            "printf '%s\\n%s' \"$ZORA_CONTEXT\" \"$1\" > \"$HOME/prompt-$ZORA_SESSION.txt\"; echo \"default $ZORA_SESSION\"",
            &[],
        ),
    );
    edit_config(&cfg, |doc| {
        doc["speakReplies"] = json!(true);
        doc["talk"] = json!({"enabled": true, "harness": "talker"});
        doc["harnesses"]["talker"] = json!({"type": "argv", "workspace": env.home.join("ws"), "executable": "/bin/sh",
            "args": ["-c", "case \"$1\" in *'tell Anna'*) echo 'Tell Anna the fix is merged.';; *) echo 'What question?';; esac",
                     "zora", "{prompt}"]});
        doc["desktopLane"] = json!({"command": ["/bin/sh", "-c", "exit 3", "zora", "{prompt}"]});
    });
    let child = env.start_with(&cfg, &[("ZORA_PLATFORM", say.to_str().unwrap())]);
    let done = wait_for(Duration::from_secs(40), || {
        let jobs: Vec<_> = env
            .commands()
            .into_iter()
            .filter(|c| c.3.as_deref().is_some_and(|s| s.starts_with("default")))
            .collect();
        (jobs.len() == 2).then_some(jobs)
    });
    let (_, err) = term_and_collect(child);
    let jobs = done.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    let spoken = std::fs::read_to_string(&said).unwrap_or_default();
    assert!(spoken.contains("Tell Anna the fix is merged."), "{spoken}");
    assert!(spoken.contains("takes the watch."), "{spoken}");
    let rows = env.commands();
    let passed = rows
        .iter()
        .filter(|c| c.0.starts_with("desk-") && c.2 == "passed")
        .count();
    assert_eq!(
        passed, 1,
        "only the worded command tries the desktop helper: {rows:?}"
    );
    let brief = |job: &(String, String, String, Option<String>)| {
        let session = job
            .3
            .as_deref()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .to_string();
        std::fs::read_to_string(env.home.join(format!("prompt-{session}.txt"))).unwrap()
    };
    let pinned = "What Zora proposed last, as the person heard it (\"that\" or \"it\" in the command means this): \
                  \"Tell Anna the fix is merged.\"";
    let (first, second) = (brief(&jobs[0]), brief(&jobs[1]));
    assert!(
        first.contains("Zora: Tell Anna the fix is merged."),
        "{first}"
    );
    assert!(first.contains(pinned), "{first}");
    assert!(first.ends_with("draft that in Slack"), "{first}");
    assert!(second.contains(pinned), "{second}");
    assert!(second.ends_with("Do what Zora proposed last."), "{second}");
}

/// `speakReplies` where nothing can speak: the agent isn't told that its reply will be read aloud.
#[cfg(unix)]
#[test]
fn without_a_platform_program_agents_are_not_told_that_zora_speaks() {
    let env = Env::new();
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, review the code. Do it, Zora.", "durMs": 800}]),
        sh(
            "echo \"speaks=${ZORA_SPEAKS:-no} tools=${ZORA_TOOLS:-no}\"",
            &[],
        ),
    );
    edit_config(&cfg, |doc| {
        doc["speakReplies"] = json!(true);
        doc["capabilities"] = json!({"screenshot": {"enabled": true}});
    });
    let child = env.start_with(&cfg, &[("ZORA_PLATFORM", "/nonexistent/zora-platform")]);
    let said = wait_for(Duration::from_secs(30), || {
        env.commands().into_iter().find_map(|c| c.3)
    });
    let (_, err) = term_and_collect(child);
    assert_eq!(said.as_deref(), Some("speaks=no tools=no"), "{err}");
    assert!(err.contains("no screen or speech"), "{err}");
}

/// With speech off, "Zora, status." is still answered by Zora itself (shown, never run as a job), and a stop ending
/// in "answer me" doesn't stop anything.
#[cfg(unix)]
#[test]
fn status_without_speech_is_shown_and_answer_me_never_stops_a_job() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, review the code. Do it, Zora.", "durMs": 800},
            {"delayMs": 1500, "say": "Hey Zora, stop everything. Answer me.", "durMs": 800},
            {"delayMs": 1500, "say": "Zora, status.", "durMs": 600}
        ]),
        sh(
            "case \"$1\" in *review*) sleep 5;; esac; echo \"done: $1\"",
            &[],
        ),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(40), || {
        let rows = env.commands();
        (rows.iter().filter(|c| c.3.is_some()).count() == 2).then_some(rows)
    });
    let (_, err) = term_and_collect(child);
    let rows = done.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    assert_eq!(rows.len(), 2, "status made no job: {rows:?}");
    let review = rows.iter().find(|c| c.1 == "review the code").unwrap();
    assert_eq!(
        (review.2.as_str(), review.3.as_deref()),
        ("succeeded", Some("done: review the code")),
        "{rows:?}"
    );
    assert!(err.contains("jobSucceeded id=reply-"), "{err}");
}

/// "Stop everything" stops the running job and the one waiting behind it; both end as cancelled, none stays queued.
#[cfg(unix)]
#[test]
fn stop_everything_ends_running_and_waiting_jobs() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, review A. Do it, Zora.", "durMs": 800},
            {"delayMs": 1000, "say": "Hey Zora, review B. Do it, Zora.", "durMs": 800},
            {"delayMs": 1500, "say": "Hey Zora, stop everything. Do it, Zora.", "durMs": 800}
        ]),
        sh("sleep 20; echo \"done: $1\"", &[]),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(30), || {
        let rows = env.commands();
        (rows.len() == 2 && rows.iter().all(|c| c.2 == "failed")).then_some(rows)
    });
    let (_, err) = term_and_collect(child);
    let rows = done.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    assert!(
        rows.iter().all(|c| c.3.as_deref() == Some("cancelled")),
        "{rows:?}"
    );
}

/// A desktop lane that is full rejects the next command; it doesn't hand a desktop command to a worker.
#[cfg(unix)]
#[test]
fn a_full_desktop_lane_rejects_instead_of_using_a_worker() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, show me Firefox. Do it, Zora.", "durMs": 600},
            {"delayMs": 700, "say": "Hey Zora, show me Safari. Do it, Zora.", "durMs": 600},
            {"delayMs": 700, "say": "Hey Zora, show me Notes. Do it, Zora.", "durMs": 600},
            {"delayMs": 700, "say": "Hey Zora, show me Mail. Do it, Zora.", "durMs": 600}
        ]),
        sh("echo \"worker: $1\"", &[]),
    );
    edit_config(&cfg, |doc| {
        doc["desktopLane"] =
            json!({"command": ["/bin/sh", "-c", "sleep 6; echo shown", "zora", "{prompt}"]});
    });
    let daemon = env.start_daemon(&cfg);
    let full = wait_for(Duration::from_secs(30), || {
        let rows = env.commands();
        (rows
            .iter()
            .filter(|c| c.3.as_deref() == Some("shown"))
            .count()
            >= 1)
            .then_some(rows)
    });
    daemon.wait_log("desktop lane full or closed", Duration::from_secs(15));
    let (_, err) = daemon.stop();
    let rows = full.unwrap_or_else(|| panic!("commands: {:?}; stderr:\n{err}", env.commands()));
    assert!(err.contains("desktop lane full or closed"), "{err}");
    let workers: Vec<_> = rows.iter().filter(|c| !c.0.starts_with("desk-")).collect();
    assert!(
        workers.is_empty(),
        "a desktop command reached a worker: {rows:?}"
    );
}

/// "Stop everything" while a command is still with the desktop helper: when the helper passes on it, it doesn't go
/// on to a worker.
#[cfg(unix)]
#[test]
fn stop_everything_also_stops_a_command_still_with_the_desktop_helper() {
    let env = Env::new();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, write the notes. Do it, Zora.", "durMs": 800},
            {"delayMs": 1000, "say": "Hey Zora, stop everything. Do it, Zora.", "durMs": 800}
        ]),
        sh("echo \"worker: $1\"", &[]),
    );
    edit_config(&cfg, |doc| {
        doc["desktopLane"] =
            json!({"command": ["/bin/sh", "-c", "sleep 4; exit 3", "zora", "{prompt}"]});
    });
    let daemon = env.start_daemon(&cfg);
    let passed = wait_for(Duration::from_secs(30), || {
        let rows = env.commands();
        rows.iter()
            .any(|c| c.0.starts_with("desk-") && c.2 == "passed")
            .then_some(())
    });
    daemon.wait_log(
        "a desktop try won't go on to a worker",
        Duration::from_secs(15),
    );
    let (_, err) = daemon.stop();
    let rows = env.commands();
    assert!(passed.is_some(), "commands: {rows:?}; stderr:\n{err}");
    assert!(
        err.contains("a desktop try won't go on to a worker"),
        "{err}"
    );
    let workers: Vec<_> = rows.iter().filter(|c| !c.0.starts_with("desk-")).collect();
    assert!(
        workers.is_empty(),
        "the stopped command reached a worker: {rows:?}"
    );
}

#[cfg(unix)]
#[test]
fn jobs_cancel_drops_a_queued_job_without_starting_it() {
    let env = Env::new();
    let ran_second = env.home.join("second-ran");
    let rs = ran_second.display().to_string();
    let cfg = env.config(
        json!([
            {"delayMs": 3500, "say": "Hey Zora, first task. Do it, Zora.", "durMs": 600},
            {"delayMs": 900, "say": "Hey Zora, second task. Do it, Zora.", "durMs": 600}
        ]),
        sh(
            &format!("case \"$1\" in *second*) echo ran > {rs};; esac; sleep 20; echo done"),
            &[],
        ),
    );
    let child = env.start(&cfg);
    let queued_id = wait_for(Duration::from_secs(20), || {
        let jobs = env.jobs();
        let has_running = jobs.iter().any(|j| j.status == "running");
        let queued = jobs.iter().find(|j| j.status == "queued")?;
        has_running.then(|| queued.id.clone())
    });
    let out = queued_id
        .as_ref()
        .map(|id| env.cmd().args(["jobs", "cancel", id]).output().unwrap());
    let cancelled = wait_for(Duration::from_secs(15), || {
        let qid = queued_id.as_deref()?;
        env.commands()
            .into_iter()
            .find(|c| c.0 == qid && c.2 == "failed" && c.3.as_deref() == Some("cancelled"))
    });
    let (_, err) = term_and_collect(child);
    let out = out.unwrap_or_else(|| panic!("second job never queued:\n{err}"));
    assert!(
        out.status.success(),
        "cancel failed: {}\n{err}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(cancelled.is_some(), "queued job was not cancelled:\n{err}");
    assert!(
        !ran_second.exists(),
        "cancelled queued job still executed:\n{err}"
    );
}

#[cfg(unix)]
#[test]
fn jobs_trace_and_commands_json_expose_session_workspace_and_output() {
    let env = Env::new();
    let cfg = env.config(
        json!([{"delayMs": 3500, "say": "Hey Zora, run diagnostic. Do it, Zora.", "durMs": 600}]),
        sh(
            "echo TRACE_STEP_ONE; echo TRACE_ERR_TWO >&2; echo FINAL_ANSWER",
            &[],
        ),
    );
    let child = env.start(&cfg);
    let done = wait_for(Duration::from_secs(20), || {
        env.commands()
            .into_iter()
            .find(|c| c.2 == "succeeded")
            .map(|c| c.0)
    });
    let (_, err) = term_and_collect(child);
    let id = done.unwrap_or_else(|| panic!("job never succeeded:\n{err}"));

    let cmds_out = env
        .cmd()
        .args(["--config", cfg.to_str().unwrap(), "commands", "--json"])
        .output()
        .unwrap();
    assert!(cmds_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&cmds_out.stdout).unwrap();
    let row = &parsed["commands"][0];
    assert_eq!(row["id"].as_str(), Some(id.as_str()));
    assert!(
        row["session_id"].as_str().is_some_and(|s| !s.is_empty()),
        "missing session_id: {row}"
    );
    assert!(
        row["workspace"].as_str().is_some_and(|w| !w.is_empty()),
        "missing workspace: {row}"
    );

    let short: String = id.chars().take(8).collect();
    let trace_out = env
        .cmd()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "jobs",
            "trace",
            &short,
            "--no-open",
        ])
        .output()
        .unwrap();
    assert!(
        trace_out.status.success(),
        "{}",
        String::from_utf8_lossy(&trace_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&trace_out.stdout);
    assert!(stdout.contains("run diagnostic"), "{stdout}");
    assert!(stdout.contains("TRACE_STEP_ONE"), "{stdout}");
    assert!(stdout.contains("TRACE_ERR_TWO"), "{stdout}");
    assert!(stdout.contains("FINAL_ANSWER"), "{stdout}");
    assert!(stdout.contains("Finished (succeeded)"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn jobs_trace_renders_pi_session_jsonl_with_no_open() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("echo ok", &[]));
    let ws = env.home.join("pi-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let canonical_ws = std::fs::canonicalize(&ws).unwrap();
    let folder = format!(
        "--{}--",
        canonical_ws
            .to_string_lossy()
            .trim_matches('/')
            .replace('/', "-")
    );
    let sess_id = "11111111-2222-4333-8444-555555555555";
    let sess_dir = env.home.join(".pi/agent/sessions").join(folder);
    std::fs::create_dir_all(&sess_dir).unwrap();
    let sess_file = sess_dir.join(format!("2026-12-28T23-00-00-000Z_{sess_id}.jsonl"));
    let jsonl = [
        json!({"type":"model_change","provider":"local","modelId":"inkling-pi"}),
        json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"check git status"}]}}),
        json!({"type":"message","message":{"role":"assistant","content":[
            {"type":"thinking","thinking":"Inspecting the repository"},
            {"type":"toolCall","name":"bash","arguments":{"command":"git status --short"}}
        ]}}),
        json!({"type":"message","message":{"role":"toolResult","toolName":"bash","isError":false,"content":[{"type":"text","text":"M src/main.rs"}]}}),
        json!({"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"One file modified."}]}}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    std::fs::write(&sess_file, jsonl).unwrap();

    let mut store = zora_core::store::Store::open(&env.db(), false).unwrap();
    store.record_command_with_meta(
        "99999999-aaaa-4bbb-8ccc-dddddddddddd",
        "check git status",
        "pi",
        "succeeded",
        Some(sess_id),
        Some(canonical_ws.to_str().unwrap()),
    );
    store.finish_command(
        "99999999-aaaa-4bbb-8ccc-dddddddddddd",
        "succeeded",
        Some(0),
        "One file modified.",
    );
    drop(store);

    let out = env
        .cmd()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "jobs",
            "trace",
            "99999999",
            "--no-open",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("model: local/inkling-pi"), "{stdout}");
    assert!(
        stdout.contains("[thinking] Inspecting the repository"),
        "{stdout}"
    );
    assert!(stdout.contains("▸ $ git status --short"), "{stdout}");
    assert!(stdout.contains("↳ bash:"), "{stdout}");
    assert!(stdout.contains("M src/main.rs"), "{stdout}");
    assert!(stdout.contains("One file modified."), "{stdout}");
    assert!(stdout.contains("Finished (succeeded)"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn jobs_cancel_and_trace_reject_ambiguous_prefixes() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("echo ok", &[]));
    let mut store = zora_core::store::Store::open(&env.db(), false).unwrap();
    store.record_command("desk-aaaa1111", "first", "desktop", "queued");
    store.record_command("desk-aaaa2222", "second", "desktop", "queued");
    drop(store);

    let cancel = env
        .cmd()
        .args(["jobs", "cancel", "desk-aaaa"])
        .output()
        .unwrap();
    assert_eq!(cancel.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&cancel.stderr).contains("ambiguous job id"),
        "{}",
        String::from_utf8_lossy(&cancel.stderr)
    );

    let trace = env
        .cmd()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "jobs",
            "trace",
            "desk-aaaa",
            "--no-open",
        ])
        .output()
        .unwrap();
    assert_eq!(trace.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&trace.stderr).contains("ambiguous job id"),
        "{}",
        String::from_utf8_lossy(&trace.stderr)
    );
}

#[cfg(unix)]
#[test]
fn jobs_trace_shows_failure_reason_even_with_trace_output_and_separates_shared_session_turns() {
    let env = Env::new();
    let cfg = env.config(json!([]), sh("echo ok", &[]));
    let custom_sessions = env.home.join("custom-pi-sessions");
    std::fs::create_dir_all(&custom_sessions).unwrap();
    let ws = env.home.join("ws-shared");
    std::fs::create_dir_all(&ws).unwrap();
    edit_config(&cfg, |doc| {
        doc["harnesses"]["pi"] = json!({
            "type": "pi",
            "workspace": ws.to_str().unwrap(),
            "extraArgs": ["--session-dir", custom_sessions.to_str().unwrap()]
        });
    });

    let sess_id = "22222222-3333-4444-8555-666666666666";
    let sess_file = custom_sessions.join(format!("2026-12-28T23-00-00-000Z_{sess_id}.jsonl"));
    // Turn 1 happened at 2020-01-01T00:00:00Z, turn 2 (the selected job) happens between
    // `record_command_with_meta` and `finish_command`, and turn 3 happens far in the future.
    let mut store = zora_core::store::Store::open(&env.db(), false).unwrap();
    store.record_command_with_meta(
        "77777777-aaaa-4bbb-8ccc-dddddddddddd",
        "second turn prompt",
        "pi",
        "running",
        Some(sess_id),
        Some(ws.to_str().unwrap()),
    );
    std::thread::sleep(Duration::from_millis(5));
    let mid_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    std::thread::sleep(Duration::from_millis(5));
    store.finish_command(
        "77777777-aaaa-4bbb-8ccc-dddddddddddd",
        "failed",
        None,
        "timed out after 900s",
    );
    drop(store);

    let jsonl = [
        json!({"type":"message","timestamp":"2020-01-01T00:00:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"OLD_TURN_SECRET"}]}}),
        json!({"type":"message","message":{"role":"assistant","timestamp":mid_ms,"content":[{"type":"text","text":"CURRENT_TURN_OUTPUT"}]}}),
        json!({"type":"message","timestamp":"2099-01-01T00:00:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"FUTURE_TURN_SECRET"}]}}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    std::fs::write(&sess_file, jsonl).unwrap();

    let out = env
        .cmd()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "jobs",
            "trace",
            "77777777",
            "--no-open",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("OLD_TURN_SECRET"), "{stdout}");
    assert!(!stdout.contains("FUTURE_TURN_SECRET"), "{stdout}");
    assert!(stdout.contains("CURRENT_TURN_OUTPUT"), "{stdout}");
    assert!(stdout.contains("1 earlier entry"), "{stdout}");
    assert!(stdout.contains("1 later follow-up entry"), "{stdout}");
    assert!(stdout.contains("Reason: timed out after 900s"), "{stdout}");
}

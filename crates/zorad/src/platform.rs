//! What only the operating system can do for the core besides the plugins: list the windows, capture the screen,
//! speak. Each OS ships one program for it, `zora-platform`, beside `zorad`; docs/protocol.md has its commands.
//! Nothing in here knows which OS it is on.

use serde::Deserialize;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zora_core::config::Config;

#[derive(Clone)]
pub struct Platform {
    program: PathBuf,
    /// The config's `path`, where the program finds the tools it needs.
    path: std::ffi::OsString,
    info: Info,
}

/// The answer to `zora-platform info`.
#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Info {
    commands: Vec<String>,
    recording_ext: String,
    recording_dir: String,
}

#[derive(Deserialize)]
struct Window {
    app: String,
    #[serde(default)]
    title: String,
}

impl Platform {
    pub fn load(config: &Config) -> Result<Platform, String> {
        let program = match std::env::var_os("ZORA_PLATFORM") {
            Some(p) => PathBuf::from(p),
            None => std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .map_err(|e| e.to_string())?
                .with_file_name(format!("zora-platform{}", std::env::consts::EXE_SUFFIX)),
        };
        let mut p = Platform {
            path: std::env::join_paths(config.search_path()).map_err(|e| e.to_string())?,
            program,
            info: Info::default(),
        };
        let mut c = p.any("info");
        let out = run(&mut c, Duration::from_secs(3))
            .map_err(|e| format!("cannot use {}: {e}", p.program.display()))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{} info: {}", p.program.display(), why.trim()));
        }
        p.info = serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("{} info: {e}", p.program.display()))?;
        Ok(p)
    }

    pub fn can(&self, command: &str) -> bool {
        self.info.commands.iter().any(|c| c == command)
    }

    pub fn command(&self, command: &str) -> Result<Command, String> {
        if !self.can(command) {
            return Err(format!("Zora can't do this here yet (`{command}`)"));
        }
        Ok(self.any(command))
    }

    fn any(&self, command: &str) -> Command {
        let mut c = Command::new(&self.program);
        c.arg(command).env("PATH", &self.path).stdin(Stdio::null());
        c
    }

    pub fn recording_ext(&self) -> &str {
        &self.info.recording_ext
    }

    /// Where recordings go: the config's folder, else the usual one for videos here.
    pub fn recording_dir(&self, config: &Config) -> String {
        match config.capabilities.screen_recording.dir.as_str() {
            "" => self.info.recording_dir.clone(),
            dir => dir.to_string(),
        }
    }

    /// Whether external media/video is actively playing on this machine (`zora-platform playing`).
    pub fn is_playing(&self) -> bool {
        self.command("playing")
            .and_then(|mut c| run(&mut c, Duration::from_millis(350)))
            .is_ok_and(|out| out.status.success())
    }

    /// (app, title) of the windows on screen, the one in front first; none when they can't be had. Asked from the service loop, so it is given
    /// up on quickly.
    pub fn windows(&self) -> Vec<(String, String)> {
        let list = self
            .command("windows")
            .and_then(|mut c| run(&mut c, Duration::from_millis(700)))
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| serde_json::from_slice::<Vec<Window>>(&out.stdout).ok());
        list.unwrap_or_default()
            .into_iter()
            .map(|w| (w.app, w.title))
            .collect()
    }
}

/// `config` without what can't be done here.
pub fn supported(config: &Config, platform: Option<&Platform>) -> Config {
    let mut c = config.clone();
    let caps = &mut c.capabilities;
    for (name, on, command) in [
        ("speakReplies", &mut c.speak_replies, "say"),
        (
            "capabilities.screenshot",
            &mut caps.screenshot.enabled,
            "screenshot",
        ),
        (
            "capabilities.screenRecording",
            &mut caps.screen_recording.enabled,
            "record",
        ),
    ] {
        if *on && !platform.is_some_and(|p| p.can(command)) {
            *on = false;
            if platform.is_some() {
                eprintln!("[zorad] {name} is on, but Zora can't do that here yet");
            }
        }
    }
    c
}

/// Runs `c` to its end, or kills it after `limit`.
pub fn run(c: &mut Command, limit: Duration) -> Result<Output, String> {
    let end = Instant::now() + limit;
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let (stdout, stderr) = (read(child.stdout.take()), read(child.stderr.take()));
    let out = finish(&mut child, &stdout, &stderr, end);
    if out.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    out.ok_or_else(|| format!("no answer in {} s", limit.as_secs_f32()))
}

fn finish(
    child: &mut Child,
    stdout: &mpsc::Receiver<Vec<u8>>,
    stderr: &mpsc::Receiver<Vec<u8>>,
    end: Instant,
) -> Option<Output> {
    let left = || end.saturating_duration_since(Instant::now());
    let stdout = stdout.recv_timeout(left()).ok()?;
    let stderr = stderr.recv_timeout(left()).ok()?;
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return Some(Output {
                status,
                stdout,
                stderr,
            });
        }
        if left().is_zero() {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Reads `from` on a thread of its own, up to 4 MiB.
fn read(from: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(from) = from {
            let _ = from.take(4 << 20).read_to_end(&mut out);
        }
        let _ = tx.send(out);
    });
    rx
}

//! Tools a job calls back into (macOS, and Linux on Hyprland): `zorad screenshot` and `zorad record`. Each one
//! refuses until its capability is enabled in the config.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use zora_core::config::{
    Config, RECORDING_EXT, create_private_dir, create_private_file, expand_tilde,
};

pub fn screenshot(config: &Config) -> Result<String, String> {
    let cap = &config.capabilities.screenshot;
    if !cap.enabled {
        return Err(off("screenshot"));
    }
    let mut capture = platform::screenshot(config)?;
    let path = new_file(&cap.dir, "screenshot", "png")?;
    let out = match capture.arg(&path).stdin(Stdio::null()).output() {
        Ok(out) => out,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            return Err(format!("cannot take a screenshot: {e}"));
        }
    };
    // The capture program may replace the reserved file, with the usual permissions: owner-only again.
    {
        use std::os::unix::fs::PermissionsExt;
        if out.status.success()
            && let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&path);
            return Err(format!("cannot make {} private: {e}", path.display()));
        }
    }
    if !out.status.success() || !has_data(&path) {
        let _ = std::fs::remove_file(&path);
        return Err(format!(
            "the screenshot failed ({}). {} {}",
            out.status,
            platform::NEEDS,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(path.display().to_string())
}

pub fn record(config: &Config, rest: &[String]) -> Result<String, String> {
    let cap = &config.capabilities.screen_recording;
    if !cap.enabled {
        return Err(off("screenRecording"));
    }
    let state = state_path();
    // One `record` at a time: two starts at once would otherwise both see "not recording" and leave a recorder
    // nobody can stop.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.with_extension("lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let running = read_state(&state).filter(|(pid, path)| alive(*pid, path));
    match rest.first().map(String::as_str) {
        Some("start") => {
            if let Some((_, path)) = running {
                return Err(format!("already recording to {path}"));
            }
            // `timeout 0` would mean no limit, and one shorter than START_WAIT would look like a failed start.
            let secs = ((cap.max_minutes * 60.0).round() as u64).max(5);
            let mut recorder = platform::recorder(config, secs)?;
            let path = new_file(&cap.dir, "recording", RECORDING_EXT)?;
            let log = state.with_extension("log");
            let started = std::fs::File::create(&log)
                .map_err(|e| e.to_string())
                .and_then(|log_file| {
                    use std::os::unix::process::CommandExt;
                    // Its own process group, so it outlives the job (the job guard reaps only the job's group).
                    recorder
                        .arg(&path)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(log_file)
                        .process_group(0)
                        .spawn()
                        .map_err(|e| format!("cannot start the recorder: {e}"))
                });
            let mut child = match started {
                Ok(c) => c,
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
            };
            // A bad device fails within a second.
            let end = Instant::now() + platform::START_WAIT;
            while !has_data(&path) && Instant::now() < end {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if (platform::START_NEEDS_DATA && !has_data(&path))
                || !matches!(child.try_wait(), Ok(None))
            {
                kill_recorder(child.id() as i32);
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                let why = std::fs::read_to_string(&log).unwrap_or_default();
                return Err(format!(
                    "recording didn't start. {} {}",
                    platform::NEEDS,
                    why.lines().rfind(|l| !l.contains("NSKVO")).unwrap_or("")
                ));
            }
            let doc = serde_json::json!({"pid": child.id(), "path": path.display().to_string()});
            if let Err(e) = std::fs::write(&state, doc.to_string()) {
                // Untracked, it couldn't be stopped: don't leave it recording.
                kill_recorder(child.id() as i32);
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                return Err(format!(
                    "cannot save the recording state, so it was stopped: {e}"
                ));
            }
            Ok(format!("recording to {}", path.display()))
        }
        Some("stop") => {
            let Some((pid, path)) = running else {
                let _ = std::fs::remove_file(&state);
                return Err("no recording is running".into());
            };
            // The recorder finishes the file on SIGINT.
            unsafe { libc::kill(pid, libc::SIGINT) };
            let end = Instant::now() + Duration::from_secs(15);
            while alive(pid, &path) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
            if alive(pid, &path) {
                kill_recorder(pid);
                let _ = std::fs::remove_file(&state);
                return Err(format!(
                    "the recorder didn't stop in time and was killed; {path} may be incomplete"
                ));
            }
            let _ = std::fs::remove_file(&state);
            if !has_data(Path::new(&path)) {
                let _ = std::fs::remove_file(&path);
                let why = std::fs::read_to_string(state.with_extension("log")).unwrap_or_default();
                return Err(format!(
                    "nothing was recorded. {}",
                    why.lines().last().unwrap_or("")
                ));
            }
            Ok(path)
        }
        Some("status") | None => Ok(match running {
            Some((_, path)) => format!("recording to {path}"),
            None => "not recording".into(),
        }),
        Some(other) => Err(format!(
            "unknown `record {other}`; use start, stop or status"
        )),
    }
}

/// `name` on the config's `path`.
fn find(config: &Config, name: &str, install: &str) -> Result<PathBuf, String> {
    config
        .search_path()
        .into_iter()
        .map(|d| Path::new(&d).join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("this needs {name} ({install}) on the config's `path`"))
}

/// The recorder's whole group: on Linux the pid is `timeout`, and killing only that leaves its child recording.
fn kill_recorder(pid: i32) {
    unsafe { libc::kill(-pid, libc::SIGKILL) };
}

/// The capture commands; the caller adds the output path as the last argument.
#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub const NEEDS: &str = "Zora.app needs Screen Recording (System Settings → Privacy & Security), and macOS \
                             applies it only after Zora is quit and reopened.";
    pub const RECORDER: &str = "ffmpeg";
    pub const START_WAIT: Duration = Duration::from_secs(6);
    /// Without Screen Recording, macOS holds ffmpeg at the permission check (and asks again) without failing it, so
    /// no file appears: it is stopped rather than left waiting.
    pub const START_NEEDS_DATA: bool = true;

    /// The shutter sound is the feedback: Zora doesn't speak a quick success.
    pub fn screenshot(_: &Config) -> Result<Command, String> {
        Ok(Command::new("/usr/sbin/screencapture"))
    }

    pub fn recorder(config: &Config, secs: u64) -> Result<Command, String> {
        let mut c = Command::new(find(config, RECORDER, "brew install ffmpeg")?);
        c.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "avfoundation", "-pixel_format", "nv12"])
            .args(["-capture_cursor", "1", "-framerate", "30"])
            .args(["-i", "Capture screen 0:none", "-t", &secs.to_string()])
            // Half the Retina size keeps the hardware encoder happy and the file small.
            .args(["-vf", "scale=trunc(iw/4)*2:-2"])
            .args(["-c:v", "h264_videotoolbox", "-allow_sw", "1"])
            .args(["-b:v", "6M", "-y"]);
        Ok(c)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub const NEEDS: &str = "Zora must run inside a Hyprland session.";
    pub const RECORDER: &str = "gpu-screen-recorder";
    pub const START_WAIT: Duration = Duration::from_secs(2);
    /// gpu-screen-recorder buffers its first frames, so an empty file says nothing.
    pub const START_NEEDS_DATA: bool = false;

    /// grim waits forever on a stuck compositor.
    pub fn screenshot(config: &Config) -> Result<Command, String> {
        let grim = find(config, "grim", "the `grim` package")?;
        let mut c = timeout(config)?;
        c.args(["--foreground", "-k", "1", "10"]).arg(grim);
        Ok(c)
    }

    fn timeout(config: &Config) -> Result<Command, String> {
        find(config, "timeout", "the `coreutils` package").map(Command::new)
    }

    /// Records the focused monitor. `timeout` ends a recording nobody stops, and passes SIGINT on to the recorder.
    pub fn recorder(config: &Config, secs: u64) -> Result<Command, String> {
        let recorder = find(config, RECORDER, "the `gpu-screen-recorder` package")?;
        #[cfg(target_os = "linux")]
        let monitor = crate::hypr::focused_monitor();
        #[cfg(not(target_os = "linux"))]
        let monitor: Option<String> = None;
        let mut c = timeout(config)?;
        // `-k` is longer than `record stop` waits, so that one reports a stuck recorder itself.
        c.args(["-k", "20", "-s", "INT", &secs.to_string()])
            .arg(recorder)
            .args(["-w", &monitor.ok_or(NEEDS)?])
            .args(["-f", "30", "-fallback-cpu-encoding", "yes", "-o"]);
        Ok(c)
    }
}

fn off(name: &str) -> String {
    format!("capabilities.{name} is off; enable it in the Zora config")
}

/// `<dir>/<stem>-YYYYMMDD-HHMMSS.<ext>`, creating the folder.
fn new_file(dir: &str, stem: &str, ext: &str) -> Result<PathBuf, String> {
    // Absolute: `record stop` may run in another folder than `record start`.
    let dir = std::path::absolute(expand_tilde(dir)).map_err(|e| e.to_string())?;
    // Private, even a folder that already existed: screen captures can show anything that was on screen, and the
    // capture program may write its file with the usual permissions.
    create_private_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot make {} private: {e}", dir.display()))?;
    }
    // SAFETY: localtime_r fills the zeroed tm from a valid time_t.
    let tm = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    let name = format!(
        "{stem}-{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    // Reserved by creating it, empty and private, so two captures in the same second never share a name (the
    // second gets -2, -3, …). The capture program then writes into it.
    for n in 1.. {
        let path = if n == 1 {
            dir.join(format!("{name}.{ext}"))
        } else {
            dir.join(format!("{name}-{n}.{ext}"))
        };
        match create_private_file(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
        }
    }
    unreachable!()
}

fn state_path() -> PathBuf {
    let dir = crate::service::database_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("recording.json")
}

fn read_state(path: &Path) -> Option<(i32, String)> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((
        v.get("pid")?.as_i64()? as i32,
        v.get("path")?.as_str()?.to_string(),
    ))
}

/// The pid is running and is still the recorder writing `path` (not a reused pid).
fn alive(pid: i32, path: &str) -> bool {
    let Some(name) = Path::new(path).file_name() else {
        return false;
    };
    Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "args="])
        .output()
        .map(|o| {
            let args = String::from_utf8_lossy(&o.stdout);
            args.contains(platform::RECORDER) && args.contains(&*name.to_string_lossy())
        })
        .unwrap_or(false)
}

/// The capture program has written something into the reserved file.
fn has_data(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
}

/// The file a running screen recording writes to; None when none runs. Cheap: no process is started.
pub fn recording_state() -> Option<String> {
    let (pid, path) = read_state(&state_path())?;
    (unsafe { libc::kill(pid, 0) } == 0).then_some(path)
}

//! Tools a job calls back into (macOS): `zorad screenshot` and `zorad record`. Each one refuses until its capability
//! is enabled in the config.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use zora_core::config::{Config, create_private_dir, create_private_file, expand_tilde};

pub fn screenshot(config: &Config) -> Result<String, String> {
    let cap = &config.capabilities.screenshot;
    if !cap.enabled {
        return Err(off("screenshot"));
    }
    let path = new_file(&cap.dir, "screenshot", "png")?;
    // The shutter sound is the feedback: Zora doesn't speak a quick success.
    let out = Command::new("/usr/sbin/screencapture")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run screencapture: {e}"))?;
    // screencapture writes a new file in place of the reserved one, with the usual permissions: owner-only again.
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
            "screencapture failed ({}). Zora.app needs Screen Recording (System Settings → Privacy & Security), and \
             macOS applies it only after Zora is quit and reopened. {}",
            out.status,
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
    let running = read_state(&state).filter(|(pid, _)| alive(*pid));
    match rest.first().map(String::as_str) {
        Some("start") => {
            if let Some((_, path)) = running {
                return Err(format!("already recording to {path}"));
            }
            let ffmpeg = config
                .search_path()
                .into_iter()
                .map(|d| Path::new(&d).join("ffmpeg"))
                .find(|p| p.is_file())
                .ok_or(
                    "screen recording needs ffmpeg (brew install ffmpeg) on the config's `path`",
                )?;
            let path = new_file(&cap.dir, "recording", "mov")?;
            let log = state.with_extension("log");
            let log_file = std::fs::File::create(&log).map_err(|e| e.to_string())?;
            let secs = format!("{}", (cap.max_minutes * 60.0).round() as u64);
            use std::os::unix::process::CommandExt;
            // Its own process group, so it outlives the job (the job guard reaps only the job's group).
            let mut child = Command::new(ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-f",
                    "avfoundation",
                ])
                .args([
                    "-pixel_format",
                    "nv12",
                    "-capture_cursor",
                    "1",
                    "-framerate",
                    "30",
                ])
                .args(["-i", "Capture screen 0:none", "-t", &secs])
                // Half the Retina size keeps the hardware encoder happy and the file small.
                .args([
                    "-vf",
                    "scale=trunc(iw/4)*2:-2",
                    "-c:v",
                    "h264_videotoolbox",
                    "-allow_sw",
                    "1",
                ])
                .args(["-b:v", "6M", "-y"])
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log_file)
                .process_group(0)
                .spawn()
                .map_err(|e| format!("cannot start ffmpeg: {e}"))?;
            // A bad device fails within a second. Without Screen Recording, macOS holds ffmpeg at the permission
            // check (and asks again) without failing it, so no file appears: stop it rather than leave it waiting.
            let end = Instant::now() + Duration::from_secs(6);
            while !has_data(&path) && Instant::now() < end {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !has_data(&path) || matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                let why = std::fs::read_to_string(&log).unwrap_or_default();
                return Err(format!(
                    "recording didn't start. Zora.app needs Screen Recording (System Settings → Privacy & Security), \
                     and macOS applies it only after Zora is quit and reopened. {}",
                    why.lines().rfind(|l| !l.contains("NSKVO")).unwrap_or("")
                ));
            }
            let doc = serde_json::json!({"pid": child.id(), "path": path.display().to_string()});
            if let Err(e) = std::fs::write(&state, doc.to_string()) {
                // Untracked, it couldn't be stopped: don't leave it recording.
                let _ = child.kill();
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
            // ffmpeg finishes the file on SIGINT.
            unsafe { libc::kill(pid, libc::SIGINT) };
            let end = Instant::now() + Duration::from_secs(15);
            while alive(pid) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
            if alive(pid) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
                let _ = std::fs::remove_file(&state);
                return Err(format!(
                    "the recorder didn't stop in time and was killed; {path} may be incomplete"
                ));
            }
            let _ = std::fs::remove_file(&state);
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

fn off(name: &str) -> String {
    format!("capabilities.{name} is off; enable it in the Zora config")
}

/// `<dir>/<stem>-YYYYMMDD-HHMMSS.<ext>`, creating the folder.
fn new_file(dir: &str, stem: &str, ext: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(expand_tilde(dir));
    // Private, even a folder that already existed: screen captures can show anything that was on screen, and
    // screencapture writes its file with the usual permissions.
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

/// The pid is running and is still ffmpeg (not a reused pid).
fn alive(pid: i32) -> bool {
    Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .ends_with("ffmpeg")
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

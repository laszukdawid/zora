//! Tools a job calls back into: `zorad screenshot` and `zorad record`. Each one refuses until its capability is enabled
//! in the config. The capturing itself is the OS's `zora-platform`; the rules here are the same everywhere.

use crate::platform::{self, Platform};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use zora_core::config::{Config, create_private_dir, create_private_file, expand_tilde};

/// A program that can't capture gives up by itself; one whose desktop asks the person first needs the time.
const ANSWER: Duration = Duration::from_secs(60);

pub fn screenshot(config: &Config) -> Result<String, String> {
    let cap = &config.capabilities.screenshot;
    if !cap.enabled {
        return Err(off("screenshot"));
    }
    let mut capture = Platform::load(config)?.command("screenshot")?;
    let path = new_file(&cap.dir, "screenshot", "png")?;
    let out = match platform::run(capture.arg(&path), ANSWER) {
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
            "the screenshot failed ({}). {}",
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
    let running = read_state(&state).filter(|(pid, path)| alive(*pid, path));
    match rest.first().map(String::as_str) {
        Some("start") => {
            if let Some((_, path)) = running {
                return Err(format!("already recording to {path}"));
            }
            // Long enough to have started before it ends.
            let secs = ((cap.max_minutes * 60.0).round() as u64).max(5);
            let platform = Platform::load(config)?;
            let mut recorder = platform.command("record")?;
            let path = new_file(
                &platform.recording_dir(config),
                "recording",
                platform.recording_ext(),
            )?;
            let log = state.with_extension("log");
            let started = std::fs::File::create(&log)
                .map_err(|e| e.to_string())
                .and_then(|log_file| {
                    use std::os::unix::process::CommandExt;
                    // Its own process group, so it outlives the job (the job guard reaps only the job's group).
                    recorder
                        .arg(&path)
                        .arg(secs.to_string())
                        .stdout(Stdio::piped())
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
            if !has_started(&mut child) {
                kill_recorder(child.id() as i32);
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                return Err(format!("recording didn't start. {}", last_line(&log)));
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
                return Err(format!(
                    "nothing was recorded. {}",
                    last_line(&state.with_extension("log"))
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

/// The recorder prints `started` once it is capturing; one that ends or stays silent hasn't.
fn has_started(child: &mut std::process::Child) -> bool {
    let Some(out) = child.stdout.take() else {
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(out.take(64)).read_line(&mut line);
        let _ = tx.send(line);
    });
    rx.recv_timeout(ANSWER)
        .is_ok_and(|line| line.trim() == "started")
}

fn last_line(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines().last().unwrap_or("").to_string()
}

/// The recorder's whole group: `zora-platform` and what it runs.
fn kill_recorder(pid: i32) {
    unsafe { libc::kill(-pid, libc::SIGKILL) };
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
            args.contains(" record ") && args.contains(&*name.to_string_lossy())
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

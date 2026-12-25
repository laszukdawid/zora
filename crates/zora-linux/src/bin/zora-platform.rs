//! `zora-platform` for Linux: what the core asks of the desktop (docs/protocol.md). The desktop so far is Hyprland;
//! another one is another branch in here.

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args[..] {
        ["info"] => {
            let commands: &[&str] = match std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
                Some(_) => &["windows", "screenshot", "record"],
                None => &[],
            };
            println!(
                "{}",
                serde_json::json!({
                    "commands": commands,
                    "recordingExt": "mp4",
                    "recordingDir": "~/Videos/Zora",
                })
            );
            Ok(())
        }
        ["windows"] => zora_linux::hypr::windows()
            .map(|w| println!("{w}"))
            .ok_or_else(|| linux::NO_DESKTOP.to_string()),
        ["screenshot", path] => linux::screenshot(path),
        ["record", path, secs] => match secs.parse() {
            Ok(secs) => linux::record(path, secs),
            Err(_) => Err(format!("not a number of seconds: {secs}")),
        },
        _ => Err(
            "usage: zora-platform info|windows|screenshot <path>|record <path> <seconds>".into(),
        ),
    };
    if let Err(e) = done {
        // Empty: the program it ran has said why.
        if !e.is_empty() {
            eprintln!("{e}");
        }
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    pub const NO_DESKTOP: &str = "Zora must run inside a Hyprland session.";

    fn missing(program: &str, e: std::io::Error) -> String {
        match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("this needs the `{program}` package, on the config's `path`")
            }
            _ => format!("cannot run {program}: {e}"),
        }
    }

    /// Becomes grim, so stopping this program stops it.
    pub fn screenshot(path: &str) -> Result<(), String> {
        Err(missing("grim", Command::new("grim").arg(path).exec()))
    }

    static STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    /// Records the focused monitor until SIGINT or for `secs`.
    pub fn record(path: &str, secs: u64) -> Result<(), String> {
        let monitor = zora_linux::hypr::focused_monitor().ok_or(NO_DESKTOP)?;
        let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, handler);
            libc::signal(libc::SIGTERM, handler);
        }
        let begun = Instant::now();
        let mut child = Command::new("gpu-screen-recorder")
            .args(["-w", &monitor, "-f", "30"])
            .args(["-fallback-cpu-encoding", "yes", "-o", path])
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| missing("gpu-screen-recorder", e))?;
        let mut started = false;
        let mut stopping: Option<Instant> = None;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(String::new())
                };
            }
            // It buffers its first frames, so an empty file says nothing; a bad device fails within a second.
            if !started
                && (std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
                    || begun.elapsed() >= Duration::from_secs(2))
            {
                started = true;
                let mut out = std::io::stdout();
                let told = out.write_all(b"started\n").and_then(|_| out.flush());
                if told.is_err() {
                    // Whoever asked has gone, and nobody else knows of this recording.
                    STOP.store(true, Ordering::Relaxed);
                }
            }
            match stopping {
                None if STOP.load(Ordering::Relaxed)
                    || begun.elapsed() >= Duration::from_secs(secs) =>
                {
                    // It finishes the file on SIGINT.
                    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
                    stopping = Some(Instant::now());
                }
                Some(t) if t.elapsed() >= Duration::from_secs(20) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("the recorder didn't stop and was killed".into());
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this zora-platform is Linux-only");
    std::process::exit(1);
}

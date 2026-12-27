//! `zora-platform` for Linux: what the core asks of the desktop (docs/protocol.md). Hyprland is asked directly; every
//! other desktop (GNOME on Ubuntu and Fedora, KDE Plasma) through its portal, which has no list of windows.

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
    let done = match args[..] {
        ["info"] => {
            let (base_commands, ext): (&[&str], _) = if hyprland {
                (&["windows", "screenshot", "record"], "mp4")
            } else if zora_linux::portal::available() {
                (&["screenshot", "record"], "webm")
            } else {
                (&[], "")
            };
            let mut commands: Vec<&str> = base_commands.to_vec();
            commands.push("playing");
            if linux::chime_ready() {
                commands.push("chime");
            }
            if linux::say_ready() {
                commands.push("say");
            }
            println!(
                "{}",
                serde_json::json!({
                    "commands": commands,
                    "recordingExt": ext,
                    "recordingDir": "~/Videos/Zora",
                })
            );
            Ok(())
        }
        ["windows"] => zora_linux::hypr::windows()
            .map(|w| println!("{w}"))
            .ok_or_else(|| linux::NO_HYPRLAND.to_string()),
        ["screenshot", path] if hyprland => linux::grim(path),
        ["screenshot", path] => linux::wait(zora_linux::portal::screenshot(path)),
        ["record", path, secs] => match secs.parse() {
            Ok(secs) if hyprland => linux::record_hyprland(path, secs),
            Ok(secs) => linux::record_portal(path, secs),
            Err(_) => Err(format!("not a number of seconds: {secs}")),
        },
        ["say"] => linux::say(),
        ["chime", name] => linux::chime(name),
        ["playing"] => {
            if linux::is_media_playing() {
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
        _ => Err(
            "usage: zora-platform info|windows|screenshot <path>|record <path> <seconds>|say|chime <name>|playing"
                .into(),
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
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    pub const NO_HYPRLAND: &str = "Hyprland doesn't answer.";

    fn missing(program: &str, package: &str, e: std::io::Error) -> String {
        match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("this needs {program} ({package}) on the config's `path`")
            }
            _ => format!("cannot run {program}: {e}"),
        }
    }

    pub fn wait<T>(f: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        runtime()?.block_on(f)
    }

    fn runtime() -> Result<tokio::runtime::Runtime, String> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    }

    /// Becomes grim, so stopping this program stops it.
    pub fn grim(path: &str) -> Result<(), String> {
        Err(missing(
            "grim",
            "the `grim` package",
            Command::new("grim").arg(path).exec(),
        ))
    }

    fn find_zora_speak() -> Option<std::path::PathBuf> {
        if let Ok(exe) = std::env::current_exe() {
            let sibling = exe.with_file_name("zora-speak");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("zora-speak"))
                .find(|p| p.is_file())
        })
    }

    fn tts_model_ready() -> bool {
        let dir = std::env::var_os("ZORA_TTS_MODEL")
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let base = std::env::var_os("XDG_DATA_HOME")
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| {
                        std::env::var_os("HOME")
                            .map(std::path::PathBuf::from)
                            .unwrap_or_else(|| std::path::PathBuf::from("."))
                            .join(".local/share")
                    });
                base.join("zora/models/kokoro-int8-en-v0_19")
            });
        [
            "model.int8.onnx",
            "voices.bin",
            "tokens.txt",
            "lexicon-en-us.txt",
        ]
        .iter()
        .all(|f| dir.join(f).is_file())
    }

    pub fn chime_ready() -> bool {
        find_zora_speak().is_some()
    }

    pub fn say_ready() -> bool {
        find_zora_speak().is_some() && tts_model_ready()
    }

    /// Becomes `zora-speak --chime <name>`, playing a built-in sound decoration with zero model load.
    pub fn chime(name: &str) -> Result<(), String> {
        if std::env::var_os("ZORA_SKIP_IF_PLAYING").is_some_and(|v| v == "1") && is_media_playing()
        {
            std::process::exit(EXIT_SKIPPED_PLAYING);
        }
        let program = find_zora_speak().unwrap_or_else(|| std::path::PathBuf::from("zora-speak"));
        Err(missing(
            "zora-speak",
            "zora-speak",
            Command::new(program).args(["--chime", name]).exec(),
        ))
    }

    /// Exit code returned when `ZORA_SKIP_IF_PLAYING=1` and active media playback is detected.
    const EXIT_SKIPPED_PLAYING: i32 = 75;

    pub fn is_media_playing() -> bool {
        let mpris = runtime()
            .map(|rt| rt.block_on(zora_linux::mpris::is_media_playing()))
            .unwrap_or(false);
        mpris || zora_linux::pw::is_standalone_player_running()
    }

    /// Becomes zora-speak, so stopping this program stops speech immediately.
    pub fn say() -> Result<(), String> {
        if std::env::var_os("ZORA_SKIP_IF_PLAYING").is_some_and(|v| v == "1") && is_media_playing()
        {
            std::process::exit(EXIT_SKIPPED_PLAYING);
        }
        let program = find_zora_speak().unwrap_or_else(|| std::path::PathBuf::from("zora-speak"));
        Err(missing(
            "zora-speak",
            "zora-speak (`zora-speak setup`)",
            Command::new(program).exec(),
        ))
    }

    static STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    /// The focused monitor. gpu-screen-recorder buffers its first frames, so an empty file says nothing; a bad device
    /// fails within a second.
    pub fn record_hyprland(path: &str, secs: u64) -> Result<(), String> {
        let monitor = zora_linux::hypr::focused_monitor().ok_or(NO_HYPRLAND)?;
        let mut c = Command::new("gpu-screen-recorder");
        c.args(["-w", &monitor, "-f", "30"])
            .args(["-fallback-cpu-encoding", "yes", "-o", path]);
        supervise(c, "its package", path, secs, Some(Duration::from_secs(2)))
    }

    /// The monitor the person picks when the desktop asks, with GStreamer.
    pub fn record_portal(path: &str, secs: u64) -> Result<(), String> {
        let packages = "gstreamer1.0-tools on Ubuntu, gstreamer1 on Fedora";
        // Before the desktop asks the person anything.
        Command::new("gst-launch-1.0")
            .arg("--version")
            .output()
            .map_err(|e| missing("gst-launch-1.0", packages, e))?;
        let rt = runtime()?;
        let cast = rt.block_on(zora_linux::portal::cast())?;
        let fd = cast.remote.as_raw_fd();
        // SAFETY: a plain flag change on a descriptor `cast` owns; the recorder inherits it.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut c = Command::new("gst-launch-1.0");
        // -e: finish the file on SIGINT. A still screen sends no frames, so the last one is repeated, and is too small
        // to fill a buffer: unbuffered, the file shows that it has started.
        c.args(["-q", "-e", "pipewiresrc", &format!("fd={fd}")])
            .args([&format!("path={}", cast.node), "do-timestamp=true"])
            .args(["keepalive-time=1000", "resend-last=true"])
            .args(["!", "videorate", "max-rate=30", "!", "videoconvert"])
            .args(["!", "vp8enc", "deadline=1", "cpu-used=8", "threads=4"])
            .args(["target-bitrate=6000000", "keyframe-max-dist=60"])
            .args(["!", "webmmux", "!", "filesink", "buffer-mode=unbuffered"])
            .arg(format!("location={path}"));
        supervise(c, packages, path, secs, None)
    }

    /// Runs the recorder `c` until SIGINT or for `secs`. It has started once `path` has data, or after `settled`
    /// when it can't be told that way.
    fn supervise(
        mut c: Command,
        package: &str,
        path: &str,
        secs: u64,
        settled: Option<Duration>,
    ) -> Result<(), String> {
        let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, handler);
            libc::signal(libc::SIGTERM, handler);
        }
        let name = c.get_program().to_string_lossy().into_owned();
        let begun = Instant::now();
        let mut child = c
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| missing(&name, package, e))?;
        let mut started = false;
        let mut stopping: Option<Instant> = None;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() && !started {
                    Err(format!("{name} recorded nothing"))
                } else if status.success() {
                    Ok(())
                } else {
                    Err(String::new())
                };
            }
            if !started
                && (std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
                    || settled.is_some_and(|s| begun.elapsed() >= s))
            {
                started = true;
                let mut out = std::io::stdout();
                let told = out.write_all(b"started\n").and_then(|_| out.flush());
                if told.is_err() {
                    // Whoever asked has gone, and nobody else knows of this recording.
                    STOP.store(true, Ordering::Relaxed);
                }
            }
            if !started && begun.elapsed() >= Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} recorded nothing in 10 s"));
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

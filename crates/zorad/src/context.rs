//! What Zora knows when a command arrives, handed to the agent so it starts without looking around: the windows on
//! screen, the latest captures, whether a recording runs, other jobs, and what was just said.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use zora_core::clock::Ns;
use zora_core::config::{Config, RECORDING_EXT, expand_tilde};
use zora_core::model::Speaker;

pub struct Context {
    enabled: bool,
    keep: Duration,
    screenshots: String,
    recordings: String,
    /// The owner's speech heard recently, oldest first: when it arrived, when it was said (start, end) and the text.
    heard: VecDeque<(Instant, Ns, Ns, String)>,
    /// Admitted jobs not finished yet, with what was asked.
    jobs: HashMap<String, (Instant, String)>,
}

impl Context {
    pub fn new(config: &Config) -> Context {
        let mut c = Context {
            enabled: false,
            keep: Duration::ZERO,
            screenshots: String::new(),
            recordings: String::new(),
            heard: VecDeque::new(),
            jobs: HashMap::new(),
        };
        c.reload(config);
        c
    }

    pub fn reload(&mut self, config: &Config) {
        self.enabled = config.context.enabled;
        self.keep =
            Duration::try_from_secs_f64(config.context.transcript_seconds).unwrap_or_default();
        self.screenshots = config.capabilities.screenshot.dir.clone();
        self.recordings = config.capabilities.screen_recording.dir.clone();
    }

    /// Only what voice ID scores as the owner's is kept: other people's, mixed and unscored speech never reaches an
    /// agent. Without an enrolled voice nothing is (what the person asks Zora reaches the agent as the command).
    pub fn heard(&mut self, speaker: Speaker, start: Ns, end: Ns, text: &str) {
        if !self.enabled || self.keep.is_zero() || speaker != Speaker::Me {
            return;
        }
        self.heard
            .push_back((Instant::now(), start, end, text.trim().to_string()));
        while self
            .heard
            .front()
            .is_some_and(|(t, ..)| t.elapsed() > self.keep)
            || self.heard.len() > 200
        {
            self.heard.pop_front();
        }
    }

    /// Speech said from `from` to `to` turned out to be dictation (the store retags it the same way): forget it.
    pub fn retag(&mut self, from: Ns, to: Ns) {
        self.heard.retain(|(_, s, e, _)| !(*e >= from && *s <= to));
    }

    pub fn job_queued(&mut self, id: &str, text: &str) {
        self.jobs.insert(id.into(), (Instant::now(), text.into()));
    }

    pub fn job_done(&mut self, id: &str) {
        self.jobs.remove(id);
    }

    /// The block for the command `id`; None when context is off.
    pub fn describe(&self, id: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let mut s = String::from(
            "What Zora sees as this command arrives (gathered by Zora; use it before looking things up):\n",
        );
        s += &screen();
        #[cfg(unix)]
        let rec = crate::tools::recording_state();
        #[cfg(not(unix))]
        let rec: Option<String> = None;
        s += &match rec {
            Some(path) => format!("- A screen recording is running, into {path}\n"),
            None => "- No screen recording is running\n".into(),
        };
        for (what, dir, ext) in [
            ("screenshot", &self.screenshots, "png"),
            ("recording", &self.recordings, RECORDING_EXT),
        ] {
            if let Some((path, age)) = newest(&expand_tilde(dir), ext) {
                s += &format!("- Latest {what}: {} ({} ago)\n", path, ago(age));
            }
        }
        let mut others: Vec<_> = self.jobs.iter().filter(|(j, _)| *j != id).collect();
        others.sort_by_key(|(_, (t, _))| *t);
        for (_, (t, text)) in others {
            s += &format!(
                "- Another job, started {} ago: \"{}\"\n",
                ago(t.elapsed()),
                clip(text, 160)
            );
        }
        let heard: Vec<_> = self
            .heard
            .iter()
            .filter(|(t, ..)| t.elapsed() <= self.keep)
            .collect();
        if !heard.is_empty() {
            s += &format!(
                "- What the person said in the last {} s, oldest first (speech-to-text, so words may be wrong):\n",
                self.keep.as_secs()
            );
            for (.., text) in heard {
                s += &format!("  {}\n", clip(text, 400));
            }
        }
        Some(s)
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn ago(d: Duration) -> String {
    match d.as_secs() {
        s if s < 90 => format!("{s} s"),
        s if s < 90 * 60 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

fn newest(dir: &str, ext: &str) -> Option<(String, Duration)> {
    std::fs::read_dir(Path::new(dir))
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == ext))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, m)| *m)
        .map(|(p, m)| {
            (
                p.display().to_string(),
                SystemTime::now().duration_since(m).unwrap_or_default(),
            )
        })
}

/// The windows on screen, front to back.
fn screen() -> String {
    #[cfg(target_os = "macos")]
    let windows = mac::windows();
    #[cfg(target_os = "linux")]
    let windows = crate::hypr::windows();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let windows: Vec<(String, String)> = vec![];
    let Some(((app, title), rest)) = windows.split_first() else {
        return String::new();
    };
    let named = |app: &str, title: &str| {
        if title.is_empty() {
            app.to_string()
        } else {
            format!("{app} — \"{}\"", clip(title, 160))
        }
    };
    let mut s = format!("- In front: {}\n", named(app, title));
    let others: Vec<String> = rest.iter().take(8).map(|(a, t)| named(a, t)).collect();
    if !others.is_empty() {
        s += &format!("- Also on screen: {}\n", others.join("; "));
    }
    s
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CString, c_char, c_void};

    type Ref = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    const ON_SCREEN_ONLY: u32 = 1;
    const EXCLUDE_DESKTOP: u32 = 16;
    const SINT32: isize = 3;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Ref;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(a: Ref) -> isize;
        fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
        fn CFDictionaryGetValue(d: Ref, key: Ref) -> Ref;
        fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, enc: u32) -> Ref;
        fn CFStringGetCString(s: Ref, buf: *mut c_char, size: isize, enc: u32) -> bool;
        fn CFNumberGetValue(n: Ref, kind: isize, out: *mut c_void) -> bool;
        fn CFRelease(r: Ref);
    }

    struct Key(Ref);

    impl Key {
        fn new(s: &str) -> Key {
            let c = CString::new(s).unwrap();
            Key(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) }
            }
        }
    }

    fn string(r: Ref) -> String {
        if r.is_null() {
            return String::new();
        }
        let mut buf = vec![0 as c_char; 1024];
        if unsafe { CFStringGetCString(r, buf.as_mut_ptr(), buf.len() as isize, UTF8) } {
            unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        } else {
            String::new()
        }
    }

    /// (app, window title) of the ordinary windows on screen, front to back. Titles need Screen Recording, which
    /// Zora.app holds; without it they are empty.
    pub fn windows() -> Vec<(String, String)> {
        let (owner, name, layer) = (
            Key::new("kCGWindowOwnerName"),
            Key::new("kCGWindowName"),
            Key::new("kCGWindowLayer"),
        );
        let list = unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP, 0) };
        if list.is_null() {
            return vec![];
        }
        let mut out: Vec<(String, String)> = Vec::new();
        for i in 0..unsafe { CFArrayGetCount(list) } {
            let w = unsafe { CFArrayGetValueAtIndex(list, i) };
            let mut lvl: i32 = -1;
            let l = unsafe { CFDictionaryGetValue(w, layer.0) };
            if l.is_null()
                || !unsafe { CFNumberGetValue(l, SINT32, &mut lvl as *mut i32 as *mut c_void) }
                || lvl != 0
            {
                continue;
            }
            let app = string(unsafe { CFDictionaryGetValue(w, owner.0) });
            let title = string(unsafe { CFDictionaryGetValue(w, name.0) });
            // Untitled helper windows add nothing once the app is listed.
            if app.is_empty() || (title.is_empty() && out.iter().any(|(a, _)| *a == app)) {
                continue;
            }
            if !out.contains(&(app.clone(), title.clone())) {
                out.push((app, title));
            }
        }
        unsafe { CFRelease(list) };
        out
    }
}

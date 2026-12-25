//! What Zora knows when a command arrives, handed to the agent so it starts without looking around: the windows on
//! screen, the latest captures, whether a recording runs, other jobs, and what was just said.

use crate::platform::Platform;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use zora_core::clock::Ns;
use zora_core::config::{Config, expand_tilde};
use zora_core::model::Speaker;

pub struct Context {
    enabled: bool,
    platform: Option<Platform>,
    keep: Duration,
    screenshots: String,
    recordings: String,
    /// The owner's speech heard recently, oldest first: when it arrived, when it was said (start, end) and the text.
    heard: VecDeque<(Instant, Ns, Ns, String)>,
    /// Admitted jobs not finished yet, with what was asked.
    jobs: HashMap<String, (Instant, String)>,
}

impl Context {
    pub fn new(config: &Config, platform: Option<&Platform>) -> Context {
        let mut c = Context {
            enabled: false,
            platform: None,
            keep: Duration::ZERO,
            screenshots: String::new(),
            recordings: String::new(),
            heard: VecDeque::new(),
            jobs: HashMap::new(),
        };
        c.reload(config, platform);
        c
    }

    pub fn reload(&mut self, config: &Config, platform: Option<&Platform>) {
        self.platform = platform.cloned();
        self.enabled = config.context.enabled;
        self.keep =
            Duration::try_from_secs_f64(config.context.transcript_seconds).unwrap_or_default();
        self.screenshots = config.capabilities.screenshot.dir.clone();
        self.recordings = platform.map_or_else(
            || config.capabilities.screen_recording.dir.clone(),
            |p| p.recording_dir(config),
        );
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
        if let Some(p) = &self.platform {
            s += &screen(&p.windows());
        }
        #[cfg(unix)]
        let rec = crate::tools::recording_state();
        #[cfg(not(unix))]
        let rec: Option<String> = None;
        s += &match rec {
            Some(path) => format!("- A screen recording is running, into {path}\n"),
            None => "- No screen recording is running\n".into(),
        };
        let video = self.platform.as_ref().map_or("", Platform::recording_ext);
        for (what, dir, ext) in [
            ("screenshot", &self.screenshots, "png"),
            ("recording", &self.recordings, video),
        ] {
            if let Some((path, age)) = newest(&expand_tilde(dir), what, ext) {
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

/// The latest file `zorad` named `<what>-….<ext>`.
fn newest(dir: &str, what: &str, ext: &str) -> Option<(String, Duration)> {
    std::fs::read_dir(Path::new(dir))
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(&format!(".{ext}"))
                .and_then(|n| n.strip_prefix(what))
                .is_some_and(|r| r.starts_with('-'))
        })
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        // An empty one was only reserved.
        .filter(|(_, m)| m.is_file() && m.len() > 0)
        .filter_map(|(p, m)| Some((p, m.modified().ok()?)))
        .max_by_key(|(_, m)| *m)
        .map(|(p, m)| {
            (
                p.display().to_string(),
                SystemTime::now().duration_since(m).unwrap_or_default(),
            )
        })
}

/// The windows on screen, front to back.
fn screen(windows: &[(String, String)]) -> String {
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

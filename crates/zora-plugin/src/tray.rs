//! What a tray icon shows, as plain state: the same states, labels and menu as the macOS menu bar
//! (Sources/zora/StatusIndicator.swift). A platform tray renders `view()` and calls `zorad` for changes.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The coding agents the trays offer, as `zorad settings` harness ids and labels.
pub const AGENTS: [(&str, &str); 5] = [
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("pi", "Pi"),
    ("agy", "Antigravity"),
    ("custom", "Custom command"),
];

/// After `zorad settings set`: a running Zora applies the file only when it has no problems at all, so a save that
/// leaves any (even older ones) is not in effect yet. `None` when it is, or the output isn't settings JSON.
pub fn unapplied(settings_out: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(settings_out).ok()?;
    let problems: Vec<&str> = v["problems"]
        .as_array()?
        .iter()
        .filter_map(|p| p.as_str())
        .collect();
    (!problems.is_empty()).then(|| {
        format!(
            "Saved, but Zora keeps its current settings until this is fixed: {}",
            problems.join("; ")
        )
    })
}

/// The agent choices with `current` marked, plus `current` itself when it is a harness set up by hand.
pub fn agent_choices(current: &str) -> Vec<(String, String, bool)> {
    let mut c: Vec<(String, String, bool)> = AGENTS
        .iter()
        .map(|(id, label)| (id.to_string(), label.to_string(), *id == current))
        .collect();
    if !current.is_empty() && !c.iter().any(|x| x.2) {
        c.push((current.into(), current.into(), true));
    }
    c
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Listening,
    Running,
    Done,
    Failed,
    Degraded,
}

/// The icon to draw; `Paused` replaces `Idle` while listening is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Idle,
    Paused,
    Listening,
    Running,
    Done,
    Failed,
    Degraded,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Idle => "Zora: listening for your wake phrase",
            State::Listening => "Zora: heard the wake phrase, waiting for “Do it …”",
            State::Running => "Zora: running your command…",
            State::Done => "Zora: done",
            State::Failed => "Zora: command failed or was discarded",
            State::Degraded => "Zora: needs attention",
        }
    }

    fn icon(self) -> Icon {
        match self {
            State::Idle => Icon::Idle,
            State::Listening => Icon::Listening,
            State::Running => Icon::Running,
            State::Done => Icon::Done,
            State::Failed => Icon::Failed,
            State::Degraded => Icon::Degraded,
        }
    }

    /// Finished states fall back to idle after a while; listening and running stay until the next event.
    fn expires_after(self) -> Option<Duration> {
        match self {
            State::Done | State::Failed => Some(Duration::from_secs(20)),
            State::Degraded => Some(Duration::from_secs(60)),
            // A capture ends within its 3-minute limit, so a "heard you" nothing followed up on expires too.
            State::Listening => Some(Duration::from_secs(200)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub icon: Icon,
    pub tooltip: String,
    pub state_line: String,
    pub pause_label: &'static str,
    pub show_pause_hour: bool,
    pub pause_enabled: bool,
    /// Newest first, already shortened.
    pub history: Vec<String>,
    /// Applied daemon speech toggle (`speakReplies`), if reported by the core.
    pub speak_replies: Option<bool>,
    /// Whether this platform can speak (`zora-platform info` advertises `say`).
    pub speech_available: Option<bool>,
    /// Latest allowlisted tool step of a running worker job (e.g. `"ran the tests"`).
    pub active_step: Option<String>,
    /// Applied `voice.commands` (`"anyone"` or `"owner"`), if reported by the core.
    pub voice_commands: Option<String>,
    /// Applied `voice.threshold` cosine similarity threshold, if reported by the core.
    pub voice_threshold: Option<f32>,
    /// Applied `voice.blockWhilePlaying` toggle, if reported by the core.
    pub voice_block_while_playing: Option<bool>,
    /// Whether an owner voiceprint (`owner.json`) is currently enrolled.
    pub voice_enrolled: Option<bool>,
    /// Voiced seconds captured in the enrolled owner voiceprint, if enrolled.
    pub voice_enrolled_seconds: Option<f64>,
}

/// The pause action the tray asks `zorad` for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Pause,
    PauseHour,
    Resume,
}

impl Request {
    pub fn args(&self) -> Vec<String> {
        match self {
            Request::Pause => vec!["pause".into()],
            Request::PauseHour => vec!["pause".into(), "1h".into()],
            Request::Resume => vec!["resume".into()],
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrayModel {
    state: State,
    /// As last reported by the core; None until it has said.
    listening: Option<bool>,
    paused_until: Option<f64>,
    /// Whether the core confirmed the pause (every microphone closed); None while it waits.
    confirmed: Option<bool>,
    /// Shown instead of the state line until the core next reports its listening state.
    notice: Option<String>,
    history: VecDeque<String>,
    reset_at: Option<Instant>,
    in_flight: bool,
    /// After a saved change, when to stop waiting for the core to confirm it.
    pending_until: Option<Instant>,
    speak_replies: Option<bool>,
    speech_available: Option<bool>,
    active_step: Option<String>,
    voice_commands: Option<String>,
    voice_threshold: Option<f32>,
    voice_block_while_playing: Option<bool>,
    voice_enrolled: Option<bool>,
    voice_enrolled_seconds: Option<f64>,
}

impl Default for TrayModel {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayModel {
    pub fn new() -> Self {
        TrayModel {
            state: State::Idle,
            listening: None,
            paused_until: None,
            confirmed: Some(true),
            notice: None,
            history: VecDeque::new(),
            reset_at: None,
            in_flight: false,
            pending_until: None,
            speak_replies: None,
            speech_available: None,
            active_step: None,
            voice_commands: None,
            voice_threshold: None,
            voice_block_while_playing: None,
            voice_enrolled: None,
            voice_enrolled_seconds: None,
        }
    }

    /// Coalescible daemon state snapshot (`state` protocol message).
    pub fn set_daemon_state(
        &mut self,
        speak_replies: bool,
        speech_available: bool,
        active_step: Option<String>,
    ) {
        self.speak_replies = Some(speak_replies);
        self.speech_available = Some(speech_available);
        self.active_step = active_step;
    }

    /// Updates voice-ID state from the daemon's `state` protocol message.
    pub fn set_voice_state(
        &mut self,
        commands: Option<String>,
        threshold: Option<f32>,
        block_while_playing: Option<bool>,
        enrolled: Option<bool>,
        enrolled_seconds: Option<f64>,
    ) {
        if commands.is_some() {
            self.voice_commands = commands;
        }
        if threshold.is_some() {
            self.voice_threshold = threshold;
        }
        if block_while_playing.is_some() {
            self.voice_block_while_playing = block_while_playing;
        }
        if enrolled.is_some() {
            self.voice_enrolled = enrolled;
        }
        self.voice_enrolled_seconds = if enrolled == Some(true) {
            enrolled_seconds
        } else if enrolled == Some(false) {
            None
        } else {
            self.voice_enrolled_seconds
        };
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn listening(&self) -> Option<bool> {
        self.listening
    }

    /// `start` / `listening` from the core. A pause carrying an epoch is "pausing" until the core confirms it; an
    /// older core sends no epoch and never confirms.
    pub fn set_core_listening(
        &mut self,
        on: bool,
        until: Option<f64>,
        epoch: Option<u64>,
        confirmed: Option<bool>,
    ) {
        self.set_listening(on, until);
        if !on && epoch.is_some() {
            self.confirmed = confirmed;
        }
    }

    /// Listening state without pause confirmation.
    pub fn set_listening(&mut self, on: bool, until: Option<f64>) {
        self.confirmed = Some(true);
        self.listening = Some(on);
        self.paused_until = if on { None } else { until };
        self.pending_until = None;
        self.notice = None;
        if !on {
            self.reset_at = None;
            self.state = State::Idle;
        }
    }

    /// A `notify` from the core. Returns whether it should also be shown as a desktop notification.
    pub fn handle(&mut self, kind: &str, title: &str, body: &str, now: Instant) -> bool {
        self.handle_with_reason(kind, title, body, None, now)
    }

    /// A `notify` from the core with an optional machine-readable `reason` (decoupled from display text).
    pub fn handle_with_reason(
        &mut self,
        kind: &str,
        title: &str,
        body: &str,
        reason: Option<&str>,
        now: Instant,
    ) -> bool {
        let next = match kind {
            "captureStarted" => State::Listening,
            "commandQueued" | "jobStarted" => State::Running,
            "jobSucceeded" => State::Done,
            "jobFailed" | "captureDiscarded" => State::Failed,
            "degraded" => State::Degraded,
            _ => return true,
        };
        let cancelled = reason == Some("cancelled") || body == "cancelled";
        if kind == "captureDiscarded" && (cancelled || self.listening == Some(false)) {
            // Cancelled by voice, or cut off by a pause: back to idle, silently.
            self.state = State::Idle;
            self.reset_at = None;
            return false;
        }
        self.state = next;
        if next != State::Listening {
            self.remember(title, body);
        }
        self.reset_at = next.expires_after().map(|d| now + d);
        // jobStarted only moves the icon; the "queued" banner already said it is running.
        kind != "jobStarted"
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.reset_at.is_some_and(|t| now >= t) {
            self.reset_at = None;
            self.state = State::Idle;
            changed = true;
        }
        if self.pending_until.is_some_and(|t| now >= t) {
            self.pending_until = None;
            self.notice = Some("Zora: change saved; it applies when Zora's core is running".into());
            changed = true;
        }
        changed
    }

    /// The pause item's action, or None while a request is still running.
    pub fn toggle_request(&self) -> Option<Request> {
        if self.in_flight {
            return None;
        }
        Some(if self.listening == Some(false) {
            Request::Resume
        } else {
            Request::Pause
        })
    }

    pub fn begin(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// `zorad` answered. On success the icon still waits for the core to confirm, so it never claims the
    /// microphone is off while it is on; a core that doesn't answer gets a notice after 4 s.
    pub fn finish(&mut self, req: &Request, result: Result<(), String>, now: Instant) {
        self.in_flight = false;
        let want = *req == Request::Resume;
        match result {
            Ok(()) if self.listening != Some(want) => {
                self.pending_until = Some(now + Duration::from_secs(4))
            }
            Ok(()) => {}
            Err(e) => {
                let verb = if want { "resume" } else { "pause" };
                self.notice = Some(format!("Zora couldn't {verb} listening: {e}"));
            }
        }
    }

    pub fn view(&self) -> View {
        let paused = self.listening == Some(false);
        let (icon, label) = if paused && self.state == State::Idle {
            let label = match (self.confirmed, self.paused_until) {
                (None, _) => "Zora: pausing…".into(),
                (Some(false), _) => {
                    return self.view_with(Icon::Degraded, "Zora: pause not confirmed".into());
                }
                (_, Some(t)) => format!("Zora: paused until {}", crate::clock::local_hhmm(t)),
                (_, None) => "Zora: paused (not listening)".into(),
            };
            (Icon::Paused, label)
        } else if self.listening.is_none() && self.state == State::Idle {
            (Icon::Paused, "Zora: waiting for the core".into())
        } else {
            (self.state.icon(), self.state.label().into())
        };
        self.view_with(icon, label)
    }

    fn view_with(&self, icon: Icon, label: String) -> View {
        let paused = self.listening == Some(false);
        View {
            icon,
            tooltip: label.clone(),
            state_line: self.notice.clone().unwrap_or(label),
            pause_label: if paused {
                "Resume Listening"
            } else {
                "Pause Listening"
            },
            show_pause_hour: !paused,
            pause_enabled: !self.in_flight,
            history: self.history.iter().cloned().collect(),
            speak_replies: self.speak_replies,
            speech_available: self.speech_available,
            active_step: self.active_step.clone(),
            voice_commands: self.voice_commands.clone(),
            voice_threshold: self.voice_threshold,
            voice_block_while_playing: self.voice_block_while_playing,
            voice_enrolled: self.voice_enrolled,
            voice_enrolled_seconds: self.voice_enrolled_seconds,
        }
    }

    fn remember(&mut self, title: &str, body: &str) {
        let text = format!("{title}: {}", body.replace('\n', " "));
        let short: String = text.chars().take(90).collect();
        let entry = if text.chars().count() > 90 {
            short + "…"
        } else {
            short
        };
        self.history.push_front(entry);
        self.history.truncate(5);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_with_problems_says_it_is_not_in_effect() {
        assert_eq!(unapplied(r#"{"problems": []}"#), None);
        assert_eq!(unapplied("not json"), None);
        let w = unapplied(r#"{"problems": ["a", "b"]}"#).unwrap();
        assert!(w.starts_with("Saved, but") && w.ends_with("a; b"), "{w}");
    }

    #[test]
    fn agent_choices_add_a_hand_configured_current_one() {
        let c = agent_choices("codex");
        assert_eq!(c.len(), 5);
        assert_eq!(c.iter().filter(|x| x.2).count(), 1);
        let c = agent_choices("mine");
        assert_eq!(c.last().unwrap(), &("mine".into(), "mine".into(), true));
    }

    #[test]
    fn waits_for_the_core_before_claiming_anything() {
        let m = TrayModel::new();
        assert_eq!(m.view().icon, Icon::Paused);
        assert_eq!(m.view().state_line, "Zora: waiting for the core");
    }

    #[test]
    fn follows_a_command_through_its_life() {
        let mut m = TrayModel::new();
        let t = Instant::now();
        m.set_listening(true, None);
        assert_eq!(m.view().icon, Icon::Idle);
        assert!(m.handle("captureStarted", "Zora", "listening", t));
        assert_eq!(m.view().icon, Icon::Listening);
        assert!(m.handle("commandQueued", "Zora: got it", "fix the bug", t));
        assert!(!m.handle("jobStarted", "Zora", "running", t), "no banner");
        assert_eq!(m.view().icon, Icon::Running);
        assert!(
            !m.tick(t + Duration::from_secs(600)),
            "running never expires"
        );
        m.handle("jobSucceeded", "Zora: done", "fixed", t);
        assert_eq!(m.view().icon, Icon::Done);
        assert!(m.tick(t + Duration::from_secs(21)));
        assert_eq!(m.state(), State::Idle);
        assert_eq!(
            m.view().history,
            [
                "Zora: done: fixed",
                "Zora: running",
                "Zora: got it: fix the bug"
            ]
        );
    }

    #[test]
    fn cancel_and_pause_return_to_idle_silently() {
        let mut m = TrayModel::new();
        let t = Instant::now();
        m.set_listening(true, None);
        m.handle("captureStarted", "Zora", "listening", t);
        assert!(!m.handle("captureDiscarded", "Zora", "cancelled", t));
        assert_eq!(m.state(), State::Idle);
        m.handle("captureStarted", "Zora", "listening", t);
        m.set_listening(false, None);
        assert_eq!(m.view().icon, Icon::Paused);
        assert!(!m.handle("captureDiscarded", "Zora", "paused", t));
        assert!(m.view().history.is_empty());
    }

    #[test]
    fn a_pause_shows_pausing_until_the_core_confirms_it() {
        let mut m = TrayModel::new();
        m.set_core_listening(true, None, Some(1), None);
        m.set_core_listening(false, None, Some(2), None);
        assert_eq!(m.view().state_line, "Zora: pausing…");
        m.set_core_listening(false, None, Some(2), Some(true));
        assert_eq!(m.view().state_line, "Zora: paused (not listening)");
        m.set_core_listening(false, None, Some(2), Some(false));
        assert_eq!(m.view().state_line, "Zora: pause not confirmed");
        assert_eq!(m.view().icon, Icon::Degraded);
        assert_eq!(m.view().pause_label, "Resume Listening");
        // An older core never confirms.
        m.set_core_listening(false, None, None, None);
        assert_eq!(m.view().state_line, "Zora: paused (not listening)");
    }

    #[test]
    fn pause_menu_matches_macos() {
        let mut m = TrayModel::new();
        m.set_listening(true, None);
        let v = m.view();
        assert_eq!(
            (v.pause_label, v.show_pause_hour),
            ("Pause Listening", true)
        );
        assert_eq!(m.toggle_request(), Some(Request::Pause));
        m.set_listening(false, Some(4_000_000_000.0));
        let v = m.view();
        assert_eq!(
            (v.pause_label, v.show_pause_hour),
            ("Resume Listening", false)
        );
        assert!(v.state_line.starts_with("Zora: paused until "));
        assert_eq!(m.toggle_request(), Some(Request::Resume));
        assert_eq!(Request::PauseHour.args(), ["pause", "1h"]);
    }

    #[test]
    fn one_request_at_a_time_and_unconfirmed_changes_get_a_notice() {
        let mut m = TrayModel::new();
        let t = Instant::now();
        m.set_listening(true, None);
        assert!(m.begin());
        assert!(!m.begin());
        assert_eq!(m.toggle_request(), None);
        assert!(!m.view().pause_enabled);
        m.finish(&Request::Pause, Ok(()), t);
        assert!(m.view().pause_enabled);
        assert_eq!(
            m.view().icon,
            Icon::Idle,
            "not paused until the core says so"
        );
        assert!(m.tick(t + Duration::from_secs(5)));
        assert!(m.view().state_line.contains("change saved"));
        m.set_listening(false, None);
        assert_eq!(m.view().state_line, "Zora: paused (not listening)");
    }

    #[test]
    fn confirmed_in_time_shows_no_notice() {
        let mut m = TrayModel::new();
        let t = Instant::now();
        m.set_listening(true, None);
        m.begin();
        m.finish(&Request::Pause, Ok(()), t);
        m.set_listening(false, None);
        assert!(!m.tick(t + Duration::from_secs(5)));
    }

    #[test]
    fn failed_request_is_shown() {
        let mut m = TrayModel::new();
        m.set_listening(true, None);
        m.begin();
        m.finish(&Request::Pause, Err("disk full".into()), Instant::now());
        assert!(
            m.view()
                .state_line
                .contains("couldn't pause listening: disk full")
        );
    }

    #[test]
    fn history_keeps_five_shortened_entries() {
        let mut m = TrayModel::new();
        let t = Instant::now();
        for i in 0..7 {
            m.handle("jobFailed", "Zora", &format!("{i} {}", "x".repeat(100)), t);
        }
        let h = m.view().history;
        assert_eq!(h.len(), 5);
        assert!(h[0].starts_with("Zora: 6 ") && h[0].ends_with('…'));
        assert_eq!(h[0].chars().count(), 91);
    }
}

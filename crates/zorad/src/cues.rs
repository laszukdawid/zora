//! Slavic Dawn (Zorya) voice cues and safe template rendering for per-event feedback.
//!
//! Each meaningful event has a configurable `{ notify, voice, phrase }` policy in `Config::events`
//! with field-level overrides on top of the Dawn defaults. This module renders the single configured
//! phrase with bounded, plain-text substitutions.

use std::collections::BTreeMap;
use zora_core::config::{Config, EventFeedback, EventFeedbackOverride};

/// Safe, plain-text values for phrase template substitution.
#[derive(Default)]
pub struct Slots<'a> {
    pub agent: Option<&'a str>,
    pub step: Option<&'a str>,
    pub duration: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub reason: Option<&'a str>,
}

/// Snapshot of event feedback overrides held by `Front`, live-reloaded from `Config`.
#[derive(Debug, Clone, Default)]
pub struct Cues {
    overrides: BTreeMap<String, EventFeedbackOverride>,
}

impl Cues {
    pub fn from_config(config: &Config) -> Self {
        Self {
            overrides: config.events.clone(),
        }
    }

    pub fn feedback(&self, key: &str) -> EventFeedback {
        let mut base = zora_core::config::default_event_feedback(key).unwrap_or(EventFeedback {
            notify: true,
            voice: false,
            sound: String::new(),
            phrase: String::new(),
        });
        if let Some(ov) = self.overrides.get(key) {
            if let Some(n) = ov.notify {
                base.notify = n;
            }
            if let Some(v) = ov.voice {
                base.voice = v;
            }
            if let Some(s) = &ov.sound {
                base.sound = s.clone();
            }
            if let Some(p) = &ov.phrase {
                base.phrase = p.clone();
            }
        }
        base
    }

    /// Returns the built-in sound decoration name for `key` if configured (and not `"none"`/empty).
    pub fn sound(&self, key: &str) -> Option<String> {
        let s = self.feedback(key).sound;
        let trimmed = s.trim();
        (!trimmed.is_empty() && trimmed != "none").then(|| trimmed.to_string())
    }

    /// Renders the spoken cue for `key` if `voice` is enabled and the rendered phrase is non-empty.
    pub fn voice(&self, key: &str, slots: &Slots<'_>) -> Option<String> {
        let fb = self.feedback(key);
        if !fb.voice {
            return None;
        }
        let rendered = render(&fb.phrase, slots);
        let trimmed = rendered.trim();
        if trimmed.is_empty() {
            // Empty summary on jobSucceeded falls back to "Daybreak." if the template was "{summary}".
            if key == "jobSucceeded" && fb.phrase.trim() == "{summary}" {
                return Some("Daybreak.".into());
            }
            return None;
        }
        Some(trimmed.to_string())
    }
}

/// Substitutes known `{slot}` placeholders with bounded plain text.
pub fn render(template: &str, slots: &Slots<'_>) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut name = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '}' {
                    closed = true;
                    break;
                }
                name.push(ch);
            }
            if !closed {
                out.push('{');
                out.push_str(&name);
                break;
            }
            let val = match name.as_str() {
                "agent" => slots.agent.unwrap_or("the agent"),
                "step" => slots.step.unwrap_or(""),
                "duration" => slots.duration.unwrap_or("a moment"),
                "summary" => slots.summary.unwrap_or(""),
                "reason" => slots.reason.unwrap_or("unknown error"),
                _ => "",
            };
            // Bound each substitution so a malformed or huge input can never bloat an utterance.
            for ch in val.chars().take(500) {
                out.push(ch);
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_dawn_defaults_and_respects_overrides() {
        let mut cfg = Config::default();
        let cues = Cues::from_config(&cfg);

        assert_eq!(cues.voice("commandQueued", &Slots::default()), None);
        assert_eq!(cues.sound("commandQueued").as_deref(), Some("dawn"));
        assert_eq!(
            cues.voice(
                "commandHandedOff",
                &Slots {
                    agent: Some("Claude"),
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("Claude takes the watch.")
        );
        assert_eq!(
            cues.voice(
                "jobProgress",
                &Slots {
                    step: Some("ran the tests"),
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("Still on watch — ran the tests.")
        );
        assert_eq!(
            cues.voice(
                "jobHeartbeat",
                &Slots {
                    duration: Some("a minute"),
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("Dawn holds — a minute in.")
        );
        assert_eq!(
            cues.voice("jobSucceeded", &Slots::default()).as_deref(),
            Some("Daybreak.")
        );
        assert_eq!(
            cues.voice(
                "jobSucceeded",
                &Slots {
                    summary: Some("All tests passed."),
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("All tests passed.")
        );
        assert_eq!(
            cues.voice(
                "jobFailed",
                &Slots {
                    reason: Some("build error"),
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("The light faltered: build error")
        );
        assert_eq!(
            cues.voice("statusIdle", &Slots::default()).as_deref(),
            Some("The sky is clear.")
        );

        // User enables voice and disables chime on commandQueued.
        cfg.events.insert(
            "commandQueued".into(),
            EventFeedbackOverride {
                voice: Some(true),
                sound: Some("none".into()),
                ..Default::default()
            },
        );
        let cues = Cues::from_config(&cfg);
        assert_eq!(
            cues.voice("commandQueued", &Slots::default()).as_deref(),
            Some("First light.")
        );
        assert_eq!(cues.sound("commandQueued"), None);
    }
}

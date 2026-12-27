//! One voice: everything Zora says goes through this queue, one utterance at a time.
//!
//! Utterances are prioritized (`Ack` > `Talk`/`Reply` > `Job` > `Progress`), coalesced so repeated cues
//! never stack back-to-back, deduplicated with per-cue cooldowns, and expired if stale. Nothing starts while
//! a command is being captured, and what the microphone hears while Zora speaks (plus a short tail) is Zora's
//! own voice, not the person's.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use zora_core::clock::{MILLI, Ns, SECOND};

/// Result of attempting to speak an utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpokenOutcome {
    /// Utterance played cleanly to completion.
    Spoken,
    /// Skipped before opening audio output because external media/audio was playing.
    SkippedPlaying,
    /// Playback failed or was aborted mid-speech.
    Failed,
}

/// What an utterance is, for priority, coalescing, TTL, and stale-drop rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Immediate acknowledgment of a newly accepted command (highest priority, bypasses QUIET, 2s TTL).
    Ack { job_id: String },
    /// The talk agent's reply to turn `n`.
    Talk(u64),
    /// Anything else said directly to the person: status, stop answers, refusals.
    Reply,
    /// A worker's final result.
    Job { job_id: String },
    /// Background periodic progress or heartbeat (lowest priority, never waives QUIET, 10s TTL).
    Progress { job_id: String },
}

impl Kind {
    /// Lower number = higher priority.
    fn priority(&self) -> u8 {
        match self {
            Kind::Ack { .. } => 0,
            Kind::Talk(_) | Kind::Reply => 1,
            Kind::Job { .. } => 2,
            Kind::Progress { .. } => 3,
        }
    }

    fn ttl(&self) -> Option<Duration> {
        match self {
            Kind::Ack { .. } => Some(ACK_TTL),
            Kind::Progress { .. } => Some(PROGRESS_TTL),
            Kind::Talk(_) | Kind::Reply | Kind::Job { .. } => None,
        }
    }

    fn job_id(&self) -> Option<&str> {
        match self {
            Kind::Ack { job_id } | Kind::Job { job_id } | Kind::Progress { job_id } => Some(job_id),
            Kind::Talk(_) | Kind::Reply => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    pub id: u64,
    pub text: String,
    /// When `Some`, plays a built-in sound decoration (`"dawn"`, `"clear"`, `"dusk"`) instead of TTS.
    pub chime: Option<String>,
    pub kind: Kind,
    /// Opens the follow-up window for this conversation once it has been said.
    pub window: Option<String>,
    /// Optional deduplication/cooldown key (e.g. `"statusIdle:the sky is clear."`).
    dedupe_key: Option<String>,
    queued: Instant,
}

/// Captured speech that starts this soon before Zora speaks is still Zora's (the recognizer's timing is loose).
const LEAD: Ns = 250 * MILLI;
/// Room echo and recognizer lag after Zora stops.
const TAIL: Ns = SECOND;
/// Someone else talking delays a normal utterance at most this long (a capture in progress delays it until it ends).
const MAX_WAIT: Duration = Duration::from_secs(5);
/// How long an Ack may wait before it is too late to be useful.
const ACK_TTL: Duration = Duration::from_secs(2);
/// How long a Progress/Heartbeat update may wait before going stale.
const PROGRESS_TTL: Duration = Duration::from_secs(10);
/// How long a span is kept: as long as the input still accepts a late segment (host `ts_ok`).
const KEEP: Ns = 15 * 60 * SECOND;
/// Utterances waiting at most; past it the lowest-priority non-talk item goes first.
const MAX_QUEUED: usize = 8;
/// The longest utterance, in characters (replies are cut to 400 before this).
const MAX_CHARS: usize = 600;

#[derive(Default)]
pub struct Voice {
    queue: VecDeque<Utterance>,
    speaking: Option<(Utterance, Ns)>,
    /// When Zora spoke, oldest first.
    spans: VecDeque<(Ns, Ns)>,
    /// Last time a dedupe key was actually spoken, for cooldown suppression.
    last_spoken: HashMap<String, Instant>,
    next: u64,
}

impl Voice {
    pub fn say(&mut self, text: String, kind: Kind, window: Option<String>) -> u64 {
        self.say_deduped(text, kind, window, None, Duration::ZERO)
            .unwrap_or(0)
    }

    /// Enqueues a built-in sound decoration (e.g. `"dawn"` chime) through the unified voice queue.
    pub fn say_chime(
        &mut self,
        chime: String,
        kind: Kind,
        window: Option<String>,
        dedupe_key: Option<String>,
        cooldown: Duration,
    ) -> Option<u64> {
        self.enqueue(
            String::new(),
            Some(chime),
            kind,
            window,
            dedupe_key,
            cooldown,
        )
    }

    /// Enqueues an utterance with optional deduplication & cooldown suppression. Returns `None` if skipped
    /// because an identical cue is already queued or was spoken within `cooldown`.
    pub fn say_deduped(
        &mut self,
        text: String,
        kind: Kind,
        window: Option<String>,
        dedupe_key: Option<String>,
        cooldown: Duration,
    ) -> Option<u64> {
        self.enqueue(text, None, kind, window, dedupe_key, cooldown)
    }

    fn enqueue(
        &mut self,
        text: String,
        chime: Option<String>,
        kind: Kind,
        window: Option<String>,
        dedupe_key: Option<String>,
        cooldown: Duration,
    ) -> Option<u64> {
        let now = Instant::now();
        if let Some(key) = &dedupe_key {
            if self
                .queue
                .iter()
                .any(|u| u.dedupe_key.as_deref() == Some(key.as_str()))
            {
                return None;
            }
            if !cooldown.is_zero()
                && self
                    .last_spoken
                    .get(key)
                    .is_some_and(|t| now.saturating_duration_since(*t) < cooldown)
            {
                return None;
            }
        }

        // Coalescing and superseding rules:
        match &kind {
            Kind::Ack { .. } => {
                // At most one queued Ack: newer replaces older.
                self.queue.retain(|u| !matches!(u.kind, Kind::Ack { .. }));
            }
            Kind::Progress { .. } => {
                // At most one queued Progress globally: newer replaces older.
                self.queue
                    .retain(|u| !matches!(u.kind, Kind::Progress { .. }));
            }
            Kind::Job { job_id } => {
                // A job's final result purges any unplayed Ack/Progress for that job, and drops any queued
                // Progress so Zora never says "Still on watch..." right before "Daybreak."
                self.queue.retain(|u| {
                    !matches!(u.kind, Kind::Progress { .. })
                        && !(matches!(u.kind, Kind::Ack { .. })
                            && u.kind.job_id() == Some(job_id.as_str()))
                });
            }
            Kind::Talk(_) | Kind::Reply => {
                // Direct replies supersede queued background progress updates.
                self.queue
                    .retain(|u| !matches!(u.kind, Kind::Progress { .. }));
            }
        }

        self.next += 1;
        let text = match text.char_indices().nth(MAX_CHARS) {
            Some((i, _)) => format!("{}…", &text[..i]),
            None => text,
        };
        if self.queue.len() >= MAX_QUEUED {
            // Drop lowest priority first: Progress -> Job -> Reply -> Ack. Talk is never evicted.
            let victim = self
                .queue
                .iter()
                .position(|u| matches!(u.kind, Kind::Progress { .. }))
                .or_else(|| {
                    self.queue
                        .iter()
                        .position(|u| matches!(u.kind, Kind::Job { .. }))
                })
                .or_else(|| self.queue.iter().position(|u| u.kind == Kind::Reply))
                .or_else(|| {
                    self.queue
                        .iter()
                        .position(|u| matches!(u.kind, Kind::Ack { .. }))
                });
            if let Some(i) = victim {
                self.queue.remove(i);
            }
        }
        self.queue.push_back(Utterance {
            id: self.next,
            text,
            chime,
            kind,
            window,
            dedupe_key,
            queued: now,
        });
        Some(self.next)
    }

    /// Purges any queued `Ack` or `Progress` belonging to `job_id` (called when a job finishes or is stopped).
    pub fn cancel_job(&mut self, job_id: &str) {
        self.queue.retain(|u| {
            !(matches!(u.kind, Kind::Ack { .. } | Kind::Progress { .. })
                && u.kind.job_id() == Some(job_id))
        });
    }

    /// The next utterance to say, if Zora may speak now: not while it speaks or a command is being captured.
    /// Per-utterance quiet and TTL rules ensure `Ack` fires immediately, `Progress` never interrupts someone
    /// talking, and stale cues are dropped silently.
    pub fn take(&mut self, capturing: bool, quiet: bool, now: Ns) -> Option<Utterance> {
        // Expire stale cues even if we can't speak right now.
        let instant_now = Instant::now();
        self.queue.retain(|u| {
            u.kind
                .ttl()
                .is_none_or(|ttl| instant_now.saturating_duration_since(u.queued) < ttl)
        });
        if self.speaking.is_some() || capturing || self.queue.is_empty() {
            return None;
        }
        // Pick the highest-priority eligible utterance (ties broken by FIFO order).
        let best_idx = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, u)| match u.kind {
                Kind::Ack { .. } => true,
                Kind::Progress { .. } => quiet,
                Kind::Talk(_) | Kind::Reply | Kind::Job { .. } => {
                    quiet || instant_now.saturating_duration_since(u.queued) >= MAX_WAIT
                }
            })
            .min_by_key(|(idx, u)| (u.kind.priority(), *idx))
            .map(|(idx, _)| idx)?;

        let u = self.queue.remove(best_idx)?;
        self.speaking = Some((u.clone(), now));
        Some(u)
    }

    /// Utterance `id` has finished with `outcome`; returns it.
    /// `SkippedPlaying` records neither an echo span nor a cooldown, because no audio was played.
    pub fn done(&mut self, id: u64, outcome: SpokenOutcome, now: Ns) -> Option<Utterance> {
        let (u, start) = self.speaking.take_if(|(u, _)| u.id == id)?;
        if outcome != SpokenOutcome::SkippedPlaying {
            self.spans.push_back((start, now));
            while self.spans.front().is_some_and(|(_, e)| now - e > KEEP) {
                self.spans.pop_front();
            }
        }
        if outcome == SpokenOutcome::Spoken
            && let Some(key) = &u.dedupe_key
        {
            self.last_spoken.insert(key.clone(), Instant::now());
            // Keep the cooldown map bounded.
            if self.last_spoken.len() > 64 {
                let cutoff = Instant::now() - Duration::from_secs(300);
                self.last_spoken.retain(|_, t| *t >= cutoff);
            }
        }
        Some(u)
    }

    /// What is being said now.
    pub fn speaking(&self) -> Option<&Kind> {
        self.speaking.as_ref().map(|(u, _)| &u.kind)
    }

    /// Forgets everything waiting to be said (speech was turned off).
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// Drops all queued `Progress` utterances (e.g. when `progressUpdates.enabled` is turned off).
    pub fn drop_progress(&mut self) {
        self.queue
            .retain(|u| !matches!(u.kind, Kind::Progress { .. }));
    }

    /// Drops queued talk replies (all, or only turn `n`'s); returns how many.
    pub fn drop_talk(&mut self, turn: Option<u64>) -> usize {
        let before = self.queue.len();
        self.queue
            .retain(|u| !matches!(u.kind, Kind::Talk(n) if turn.is_none_or(|t| t == n)));
        before - self.queue.len()
    }

    /// Whether speech heard from `start` to `end` overlaps Zora's own: while it speaks, or within the tail after.
    pub fn own(&self, start: Ns, end: Ns) -> bool {
        let overlaps = |(s, e): (Ns, Ns)| start <= e + TAIL && end >= s - LEAD;
        self.speaking
            .as_ref()
            .is_some_and(|(_, s)| overlaps((*s, Ns::MAX - TAIL)))
            || self.spans.iter().any(|&span| overlaps(span))
    }

    /// Zora is speaking now, or stopped less than the tail ago.
    pub fn echoing(&self, now: Ns) -> bool {
        self.speaking.is_some() || self.spans.back().is_some_and(|(_, e)| now - e <= TAIL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_go_before_worker_results_and_one_at_a_time() {
        let mut v = Voice::default();
        v.say(
            "job".into(),
            Kind::Job {
                job_id: "j1".into(),
            },
            None,
        );
        v.say("answer".into(), Kind::Talk(1), Some("talk".into()));
        let a = v.take(false, true, 0).unwrap();
        assert_eq!(a.text, "answer");
        assert!(v.take(false, true, 0).is_none(), "one at a time");
        assert_eq!(
            v.done(a.id, SpokenOutcome::Spoken, SECOND)
                .unwrap()
                .window
                .as_deref(),
            Some("talk")
        );
        assert_eq!(v.take(false, true, SECOND).unwrap().text, "job");
    }

    #[test]
    fn ack_bypasses_quiet_while_progress_and_replies_wait() {
        let mut v = Voice::default();
        v.say(
            "Still on watch.".into(),
            Kind::Progress {
                job_id: "j1".into(),
            },
            None,
        );
        assert!(
            v.take(false, false, 0).is_none(),
            "progress waits for quiet"
        );
        v.say(
            "First light.".into(),
            Kind::Ack {
                job_id: "j2".into(),
            },
            None,
        );
        let u = v.take(false, false, 0).unwrap();
        assert_eq!(u.text, "First light.");
        assert!(
            v.take(true, true, 0).is_none(),
            "never speaks while capturing"
        );
    }

    #[test]
    fn job_completion_purges_queued_ack_and_progress() {
        let mut v = Voice::default();
        v.say(
            "First light.".into(),
            Kind::Ack {
                job_id: "j1".into(),
            },
            None,
        );
        v.say(
            "Still on watch.".into(),
            Kind::Progress {
                job_id: "j1".into(),
            },
            None,
        );
        v.say(
            "Daybreak.".into(),
            Kind::Job {
                job_id: "j1".into(),
            },
            None,
        );
        let u = v.take(false, true, 0).unwrap();
        assert_eq!(u.text, "Daybreak.");
        v.done(u.id, SpokenOutcome::Spoken, SECOND);
        assert!(v.take(false, true, SECOND).is_none());
    }

    #[test]
    fn dedupe_and_cooldown_prevent_repeated_idle_cues() {
        let mut v = Voice::default();
        let id1 = v
            .say_deduped(
                "The sky is clear.".into(),
                Kind::Reply,
                None,
                Some("statusIdle".into()),
                Duration::from_secs(8),
            )
            .unwrap();
        // Already queued -> skipped.
        assert!(
            v.say_deduped(
                "The sky is clear.".into(),
                Kind::Reply,
                None,
                Some("statusIdle".into()),
                Duration::from_secs(8),
            )
            .is_none()
        );
        let u = v.take(false, true, 0).unwrap();
        assert_eq!(u.id, id1);
        v.done(u.id, SpokenOutcome::Spoken, SECOND);
        // Spoken within cooldown -> skipped.
        assert!(
            v.say_deduped(
                "The sky is clear.".into(),
                Kind::Reply,
                None,
                Some("statusIdle".into()),
                Duration::from_secs(8),
            )
            .is_none()
        );
    }

    #[test]
    fn skipped_playing_records_no_echo_span() {
        let mut v = Voice::default();
        let id = v.say("First light.".into(), Kind::Reply, None);
        v.take(false, true, 10 * SECOND).unwrap();
        v.done(id, SpokenOutcome::SkippedPlaying, 10 * SECOND + 50 * MILLI);
        assert!(!v.own(10 * SECOND, 11 * SECOND));
        assert!(!v.echoing(10 * SECOND + 100 * MILLI));
    }

    #[test]
    fn speech_overlapping_zoras_own_or_its_tail_is_its_own() {
        let mut v = Voice::default();
        let id = v.say("x".into(), Kind::Reply, None);
        v.take(false, true, 10 * SECOND).unwrap();
        assert!(v.own(10 * SECOND, 11 * SECOND));
        assert!(v.own(9 * SECOND + 900 * MILLI, 10 * SECOND));
        assert!(!v.own(8 * SECOND, 9 * SECOND));
        v.done(id, SpokenOutcome::Spoken, 12 * SECOND);
        assert!(v.own(11 * SECOND, 12 * SECOND));
        assert!(v.own(12 * SECOND + 500 * MILLI, 14 * SECOND));
        assert!(!v.own(13 * SECOND + 100 * MILLI, 14 * SECOND));
    }

    #[test]
    fn the_queue_is_bounded_and_drops_progress_and_worker_results_first() {
        let mut v = Voice::default();
        v.say("answer".into(), Kind::Reply, None);
        for i in 0..MAX_QUEUED {
            v.say(
                format!("job {i}"),
                Kind::Job {
                    job_id: format!("j{i}"),
                },
                None,
            );
        }
        assert_eq!(v.queue.len(), MAX_QUEUED);
        assert_eq!(v.take(false, true, 0).unwrap().text, "answer");
        let long = v.say("x".repeat(MAX_CHARS * 2), Kind::Reply, None);
        let u = v.queue.iter().find(|u| u.id == long).unwrap();
        assert_eq!(u.text.chars().count(), MAX_CHARS + 1);
        // Only replies left: a talk reply survives any number of them.
        let mut v = Voice::default();
        v.say("talk".into(), Kind::Talk(1), None);
        for i in 0..MAX_QUEUED * 2 {
            v.say(format!("status {i}"), Kind::Reply, None);
        }
        assert!(v.queue.iter().any(|u| u.kind == Kind::Talk(1)));
        assert_eq!(v.queue.len(), MAX_QUEUED);
    }

    #[test]
    fn stale_talk_replies_are_dropped() {
        let mut v = Voice::default();
        v.say("old".into(), Kind::Talk(1), None);
        v.say(
            "job".into(),
            Kind::Job {
                job_id: "j1".into(),
            },
            None,
        );
        assert_eq!(v.drop_talk(Some(1)), 1);
        assert_eq!(v.take(false, true, 0).unwrap().text, "job");
    }
}

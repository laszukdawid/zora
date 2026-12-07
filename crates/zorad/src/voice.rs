//! One voice: everything Zora says goes through this queue, one utterance at a time. Answers to the person come
//! before worker results, nothing starts while a command is being captured, and what the microphone hears while
//! Zora speaks (plus a short tail) is Zora's own voice, not the person's.

use std::collections::VecDeque;
use std::time::{Duration, Instant};
use zora_core::clock::{MILLI, Ns, SECOND};

/// What an utterance is, for dropping it when it goes stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The talk agent's reply to turn `n`.
    Talk(u64),
    /// Anything else said to the person: status, a handoff, a question back.
    Reply,
    /// A worker's result.
    Job,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    pub id: u64,
    pub text: String,
    pub kind: Kind,
    /// Opens the follow-up window for this conversation once it has been said.
    pub window: Option<String>,
    queued: Instant,
}

impl Utterance {
    fn first(&self) -> bool {
        !matches!(self.kind, Kind::Job)
    }
}

/// Captured speech that starts this soon before Zora speaks is still Zora's (the recognizer's timing is loose).
const LEAD: Ns = 250 * MILLI;
/// Room echo and recognizer lag after Zora stops.
const TAIL: Ns = SECOND;
/// Someone else talking delays an utterance at most this long (a capture in progress delays it until it ends).
const MAX_WAIT: Duration = Duration::from_secs(5);
/// How long a span is kept: as long as the input still accepts a late segment (host `ts_ok`).
const KEEP: Ns = 15 * 60 * SECOND;
/// Utterances waiting at most; past it the oldest worker result goes first, then the oldest other reply.
const MAX_QUEUED: usize = 8;
/// The longest utterance, in characters (replies are cut to 400 before this).
const MAX_CHARS: usize = 600;

#[derive(Default)]
pub struct Voice {
    queue: VecDeque<Utterance>,
    speaking: Option<(Utterance, Ns)>,
    /// When Zora spoke, oldest first.
    spans: VecDeque<(Ns, Ns)>,
    next: u64,
}

impl Voice {
    pub fn say(&mut self, text: String, kind: Kind, window: Option<String>) -> u64 {
        self.next += 1;
        let text = match text.char_indices().nth(MAX_CHARS) {
            Some((i, _)) => format!("{}…", &text[..i]),
            None => text,
        };
        if self.queue.len() >= MAX_QUEUED {
            // A talk reply is never dropped here: the conversation waits for it to be said.
            let i = self
                .queue
                .iter()
                .position(|u| u.kind == Kind::Job)
                .or_else(|| self.queue.iter().position(|u| u.kind == Kind::Reply));
            if let Some(i) = i {
                self.queue.remove(i);
            }
        }
        self.queue.push_back(Utterance {
            id: self.next,
            text,
            kind,
            window,
            queued: Instant::now(),
        });
        self.next
    }

    /// The next utterance to say, if Zora may speak now: not while it speaks or a command is being captured, and
    /// not while someone talks (`quiet` false) unless the oldest has waited `MAX_WAIT`.
    pub fn take(&mut self, capturing: bool, quiet: bool, now: Ns) -> Option<Utterance> {
        if self.speaking.is_some() || capturing || self.queue.is_empty() {
            return None;
        }
        if !quiet && self.queue.iter().all(|u| u.queued.elapsed() < MAX_WAIT) {
            return None;
        }
        let i = self.queue.iter().position(Utterance::first).unwrap_or(0);
        let u = self.queue.remove(i)?;
        self.speaking = Some((u.clone(), now));
        Some(u)
    }

    /// Utterance `id` has been said (or failed to be); returns it.
    pub fn done(&mut self, id: u64, now: Ns) -> Option<Utterance> {
        let (u, start) = self.speaking.take_if(|(u, _)| u.id == id)?;
        self.spans.push_back((start, now));
        while self.spans.front().is_some_and(|(_, e)| now - e > KEEP) {
            self.spans.pop_front();
        }
        Some(u)
    }

    /// What is being said now.
    pub fn speaking(&self) -> Option<Kind> {
        self.speaking.as_ref().map(|(u, _)| u.kind)
    }

    /// Forgets everything waiting to be said (speech was turned off).
    pub fn clear(&mut self) {
        self.queue.clear();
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
        v.say("job".into(), Kind::Job, None);
        v.say("answer".into(), Kind::Talk(1), Some("talk".into()));
        let a = v.take(false, true, 0).unwrap();
        assert_eq!(a.text, "answer");
        assert!(v.take(false, true, 0).is_none(), "one at a time");
        assert_eq!(
            v.done(a.id, SECOND).unwrap().window.as_deref(),
            Some("talk")
        );
        assert_eq!(v.take(false, true, SECOND).unwrap().text, "job");
    }

    #[test]
    fn nothing_is_said_during_a_capture_or_while_someone_talks() {
        let mut v = Voice::default();
        v.say("x".into(), Kind::Reply, None);
        assert!(v.take(true, true, 0).is_none());
        assert!(v.take(false, false, 0).is_none());
        assert!(v.take(false, true, 0).is_some());
    }

    #[test]
    fn speech_overlapping_zoras_own_or_its_tail_is_its_own() {
        let mut v = Voice::default();
        let id = v.say("x".into(), Kind::Reply, None);
        v.take(false, true, 10 * SECOND).unwrap();
        // Still speaking: anything from just before the start on is Zora's.
        assert!(v.own(10 * SECOND, 11 * SECOND));
        assert!(v.own(9 * SECOND + 900 * MILLI, 10 * SECOND));
        assert!(!v.own(8 * SECOND, 9 * SECOND));
        v.done(id, 12 * SECOND);
        // A late segment from during the speech, or inside the tail, is still dropped.
        assert!(v.own(11 * SECOND, 12 * SECOND));
        assert!(v.own(12 * SECOND + 500 * MILLI, 14 * SECOND));
        assert!(!v.own(13 * SECOND + 100 * MILLI, 14 * SECOND));
    }

    #[test]
    fn the_queue_is_bounded_and_drops_worker_results_first() {
        let mut v = Voice::default();
        v.say("answer".into(), Kind::Reply, None);
        for i in 0..MAX_QUEUED {
            v.say(format!("job {i}"), Kind::Job, None);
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
        v.say("job".into(), Kind::Job, None);
        assert_eq!(v.drop_talk(Some(1)), 1);
        assert_eq!(v.take(false, true, 0).unwrap().text, "job");
    }
}

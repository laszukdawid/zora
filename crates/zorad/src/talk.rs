//! The conversation with the talk agent: what the person said, what they heard Zora answer, and the turn in flight.
//! One model turn at a time; what the person adds meanwhile waits for the next turn, and a reply overtaken by it is
//! never said. Only replies the person actually heard enter the record, so "do it" hands over what they heard.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The record keeps the latest lines within both limits.
const MAX_LINES: usize = 16;
const MAX_CHARS: usize = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Person,
    /// A reply the person heard: what "do it" hands over.
    Zora,
    /// Zora told the person it couldn't answer.
    Sorry,
    /// Zora's answer couldn't be played: the person didn't hear it.
    Unheard,
}

/// What became of a finished talk turn.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Not the talk turn in flight (dismissed, or another job).
    Stale,
    /// The person said more meanwhile: the reply is dropped and the next turn should start.
    Again,
    /// Say this; it enters the record once heard.
    Speak(u64, String),
    /// The turn failed: say so (as turn `n`'s reply, so the record shows the person heard no answer).
    Failed(u64),
}

pub struct Talk {
    /// Names this conversation as a follow-up context; a new conversation gets a new one.
    id: String,
    lines: VecDeque<(Who, String)>,
    /// What the person said since the turn in flight started.
    pending: Vec<String>,
    /// The talk job in flight and its turn.
    running: Option<(String, u64)>,
    /// A reply waiting to be said: its turn, and whether it is an answer (not an apology for none).
    queued: Option<(u64, bool)>,
    turn: u64,
    last: Option<Instant>,
    idle: Duration,
}

impl Talk {
    pub fn new(idle: Duration) -> Talk {
        Talk {
            id: new_id(),
            lines: VecDeque::new(),
            pending: vec![],
            running: None,
            queued: None,
            turn: 0,
            last: None,
            idle,
        }
    }

    pub fn set_idle(&mut self, idle: Duration) {
        self.idle = idle;
    }

    /// The follow-up context of this conversation.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Something is in flight, or the last turn was recent.
    pub fn live(&self) -> bool {
        self.busy() || self.last.is_some_and(|t| t.elapsed() < self.idle)
    }

    /// The person hasn't heard Zora's answer to everything they said yet.
    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.pending.is_empty() || self.queued.is_some()
    }

    /// Forgets a conversation that has gone quiet.
    pub fn expire(&mut self) {
        if !self.live() && !self.lines.is_empty() {
            self.reset();
        }
    }

    /// The person said `text` to the talk agent. Returns the turn of a waiting reply it makes outdated.
    pub fn ask(&mut self, text: &str) -> Option<u64> {
        self.expire();
        self.pending.push(text.trim().to_string());
        self.last = Some(Instant::now());
        self.queued.take().map(|(turn, _)| turn)
    }

    /// Nothing is in flight and the person said something new.
    pub fn ready(&self) -> bool {
        self.running.is_none() && !self.pending.is_empty()
    }

    /// Starts the next turn as job `job` when `ready`; returns the turn, the prompt (built around `snapshot`: what
    /// Zora sees and the jobs) and what the person said.
    pub fn begin(&mut self, job: &str, snapshot: &str) -> Option<(u64, String, String)> {
        if !self.ready() {
            return None;
        }
        let new = std::mem::take(&mut self.pending);
        let mut prompt = snapshot.trim_end().to_string();
        if !self.lines.is_empty() {
            prompt += "\nThe conversation so far, oldest first (Zora's lines are what the person heard):\n";
            prompt += &self.transcript();
        }
        prompt += "\nThe person now says:\n";
        for t in &new {
            prompt += &format!("  {t}\n");
            self.push(Who::Person, t.clone());
        }
        self.turn += 1;
        self.running = Some((job.to_string(), self.turn));
        Some((self.turn, prompt, new.join(" / ")))
    }

    /// Talk job `job` finished with `reply` (None: it failed).
    pub fn finished(&mut self, job: &str, reply: Option<String>) -> Outcome {
        let Some((_, turn)) = self.running.take_if(|(j, _)| j == job) else {
            return Outcome::Stale;
        };
        self.last = Some(Instant::now());
        if !self.pending.is_empty() {
            return Outcome::Again;
        }
        self.queued = Some((turn, reply.is_some()));
        match reply {
            Some(text) => Outcome::Speak(turn, text),
            None => Outcome::Failed(turn),
        }
    }

    /// The reply of `turn` has been said; `heard` false when it couldn't be (the record says so).
    pub fn said(&mut self, turn: u64, text: &str, heard: bool) {
        let Some((_, answer)) = self.queued.take_if(|(t, _)| *t == turn) else {
            return;
        };
        let who = match (heard, answer) {
            (false, _) => Who::Unheard,
            (true, true) => Who::Zora,
            (true, false) => Who::Sorry,
        };
        // An answer the person didn't hear never reaches a model, not even as history: only that it went unheard.
        let text = if heard {
            text.to_string()
        } else {
            String::new()
        };
        self.push(who, text);
        self.last = Some(Instant::now());
    }

    /// Zora's last line, when it is an answer the person heard and nothing was said after it: what a bare "do it"
    /// hands over.
    pub fn proposal(&self) -> Option<&str> {
        match self.lines.back() {
            Some((Who::Zora, text)) => Some(text),
            _ => None,
        }
    }

    /// Work was handed over from this conversation: it stays open for the next turn.
    pub fn handed_over(&mut self) {
        self.last = Some(Instant::now());
    }

    /// Ends the conversation; returns the talk job to cancel.
    pub fn dismiss(&mut self) -> Option<String> {
        let job = self.running.take().map(|(j, _)| j);
        self.reset();
        job
    }

    /// What was said, for a worker taking over: None when nothing was.
    pub fn discussion(&self) -> Option<String> {
        (!self.lines.is_empty()).then(|| self.transcript())
    }

    fn transcript(&self) -> String {
        self.lines
            .iter()
            .map(|(who, t)| match who {
                Who::Person => format!("  Person: {t}\n"),
                Who::Zora | Who::Sorry => format!("  Zora: {t}\n"),
                Who::Unheard => "  (Zora answered, but the answer couldn't be played: the person didn't hear it)\n".into(),
            })
            .collect()
    }

    fn push(&mut self, who: Who, text: String) {
        self.lines.push_back((who, text));
        while self.lines.len() > MAX_LINES
            || (self.lines.len() > 1
                && self.lines.iter().map(|(_, t)| t.len()).sum::<usize>() > MAX_CHARS)
        {
            self.lines.pop_front();
        }
    }

    fn reset(&mut self) {
        *self = Talk::new(self.idle);
    }
}

fn new_id() -> String {
    format!("{TALK}{}", uuid::Uuid::new_v4())
}

const TALK: &str = "talk-";

/// Whether follow-up context `id` names a conversation (this one or an ended one) rather than a job.
pub fn is_talk(id: &str) -> bool {
    id.starts_with(TALK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk() -> Talk {
        Talk::new(Duration::from_secs(300))
    }

    #[test]
    fn a_reply_enters_the_record_only_once_heard() {
        let mut t = talk();
        t.ask("What should I tell Anna?");
        let (turn, prompt, _) = t.begin("j1", "- In front: Slack").unwrap();
        assert!(prompt.contains("- In front: Slack"));
        assert!(prompt.contains("The person now says:\n  What should I tell Anna?"));
        assert!(t.busy());
        assert_eq!(
            t.finished("j1", Some("Say it's merged.".into())),
            Outcome::Speak(turn, "Say it's merged.".into())
        );
        assert!(t.busy(), "not heard yet");
        assert!(!t.discussion().unwrap().contains("merged"));
        t.said(turn, "Say it's merged.", true);
        assert!(!t.busy());
        assert!(t.discussion().unwrap().contains("Zora: Say it's merged."));
    }

    #[test]
    fn what_the_person_adds_during_a_turn_goes_into_the_next_and_the_old_reply_is_dropped() {
        let mut t = talk();
        t.ask("Draft a note to Anna.");
        t.begin("j1", "").unwrap();
        t.ask("Shorter.");
        t.ask("And mention Friday.");
        assert!(t.begin("j2", "").is_none(), "one turn at a time");
        assert_eq!(t.finished("j1", Some("Long draft".into())), Outcome::Again);
        let (_, prompt, asked) = t.begin("j2", "").unwrap();
        assert_eq!(asked, "Shorter. / And mention Friday.");
        assert!(prompt.contains("Person: Draft a note to Anna."));
        assert!(prompt.contains("The person now says:\n  Shorter.\n  And mention Friday.\n"));
        assert!(!prompt.contains("Long draft"));
    }

    #[test]
    fn a_new_turn_makes_a_waiting_reply_outdated() {
        let mut t = talk();
        t.ask("a");
        t.begin("j1", "").unwrap();
        let Outcome::Speak(turn, _) = t.finished("j1", Some("r".into())) else {
            panic!()
        };
        assert_eq!(t.ask("b"), Some(turn));
        t.said(turn, "r", true);
        assert!(!t.discussion().unwrap().contains("Zora"));
    }

    #[test]
    fn a_failed_turn_or_playback_leaves_no_proposal() {
        let mut t = talk();
        t.ask("Draft a note to Anna.");
        t.begin("j1", "").unwrap();
        let Outcome::Speak(turn, text) = t.finished("j1", Some("Say it's merged.".into())) else {
            panic!()
        };
        t.said(turn, &text, true);
        assert_eq!(t.proposal(), Some("Say it's merged."));
        // A revision that fails: the person heard the apology, not a new version.
        t.ask("Shorter.");
        t.begin("j2", "").unwrap();
        assert_eq!(t.finished("j2", None), Outcome::Failed(turn + 1));
        assert!(t.busy(), "the apology isn't heard yet");
        t.said(turn + 1, "Sorry, I couldn't answer that.", true);
        assert_eq!(t.proposal(), None);
        assert!(
            t.discussion()
                .unwrap()
                .ends_with("Zora: Sorry, I couldn't answer that.\n")
        );
        // A reply that couldn't be played is marked as unheard.
        t.ask("Try again.");
        t.begin("j3", "").unwrap();
        let Outcome::Speak(turn, text) = t.finished("j3", Some("Merged.".into())) else {
            panic!()
        };
        t.said(turn, &text, false);
        assert_eq!(t.proposal(), None);
        let said = t.discussion().unwrap();
        assert!(said.contains("the person didn't hear it"), "{said}");
        assert!(!said.contains("Merged."), "{said}");
    }

    #[test]
    fn dismissing_forgets_the_conversation_and_ignores_the_late_reply() {
        let mut t = talk();
        let id = t.id().to_string();
        t.ask("a");
        t.begin("j1", "").unwrap();
        assert_eq!(t.dismiss().as_deref(), Some("j1"));
        assert_ne!(t.id(), id);
        assert_eq!(t.finished("j1", Some("late".into())), Outcome::Stale);
        assert!(t.discussion().is_none());
        assert!(!t.live());
    }
}

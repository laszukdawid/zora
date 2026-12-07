//! Which agent gets a command, and which conversation it continues.
//!
//! "Ask Claude to …" (or "Claude, …") sends a command to the harness with that spoken name, without the name. A
//! follow-up turn goes back to the harness and session of the job whose reply opened the window. Anything else goes
//! to the default harness in a new session.

use crate::config::Config;
use crate::detector::{fold, units};
use crate::harness::HarnessSpec;
use crate::model::Command;
use std::collections::{BTreeMap, VecDeque};

/// How many finished turns are remembered for follow-ups (the window only ever needs the latest few).
const KEEP: usize = 32;

/// Words before the name that don't change where a command goes.
const FILLER: [&str; 8] = ["uh", "um", "so", "okay", "ok", "please", "and", "now"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Turn {
    harness: String,
    session: String,
}

#[derive(Debug, Clone)]
pub struct Routed {
    pub harness: String,
    /// The command without the spoken name.
    pub text: String,
    pub session: String,
    /// It continues an existing conversation.
    pub resume: bool,
    pub spec: HarnessSpec,
}

#[derive(Debug, Clone)]
pub struct Router {
    specs: BTreeMap<String, HarnessSpec>,
    /// Folded spoken name → harness id.
    names: Vec<(String, String)>,
    default: String,
    /// Job id → the turn it ran, newest last.
    turns: VecDeque<(String, Turn)>,
    /// Added to every job's environment (ZORA_CONFIG).
    env: Vec<(String, String)>,
}

impl Router {
    pub fn new(config: &Config) -> Router {
        let specs = config
            .harnesses
            .iter()
            .map(|(id, h)| (id.clone(), HarnessSpec::from_config(id, h, config)))
            .collect();
        let mut names = Vec::new();
        for (id, h) in &config.harnesses {
            for n in h.spoken_names() {
                let n = fold(&n);
                if !n.is_empty() && !names.iter().any(|(m, _)| *m == n) {
                    names.push((n, id.clone()));
                }
            }
        }
        Router {
            specs,
            names,
            default: config.default_harness.clone(),
            turns: VecDeque::new(),
            env: Vec::new(),
        }
    }

    /// Every job gets `key=value` too.
    pub fn set_env(&mut self, key: &str, value: &str) {
        self.env.retain(|(k, _)| k != key);
        self.env.push((key.into(), value.into()));
    }

    /// New harness settings; the remembered turns stay.
    pub fn reload(&mut self, config: &Config) {
        let (turns, env) = (
            std::mem::take(&mut self.turns),
            std::mem::take(&mut self.env),
        );
        *self = Router::new(config);
        (self.turns, self.env) = (turns, env);
    }

    pub fn default_spec(&self) -> &HarnessSpec {
        &self.specs[&self.default]
    }

    /// What every job gets in its environment besides its harness's own (ZORA_CONFIG).
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    /// Whether job `id` is a turn this router sent to an agent (a follow-up to it goes back there).
    pub fn knows(&self, id: &str) -> bool {
        self.turns.iter().any(|(j, _)| j == id)
    }

    /// The agent session job `id` ran in.
    pub fn session_of(&self, id: &str) -> Option<&str> {
        self.turns
            .iter()
            .rev()
            .find(|(j, _)| j == id)
            .map(|(_, t)| t.session.as_str())
    }

    /// The harness a spoken word names: "claude" → "claude".
    pub fn harness_for(&self, word: &str) -> Option<&str> {
        let w = fold(word);
        self.names
            .iter()
            .find(|(n, _)| *n == w)
            .map(|(_, id)| id.as_str())
    }

    /// How Zora says a harness: its first spoken name ("Claude"), or "the agent" for one without a name.
    pub fn display(&self, harness: &str) -> String {
        match self.names.iter().find(|(_, id)| id == harness) {
            Some((n, _)) => {
                let mut c = n.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect())
                    .unwrap_or_default()
            }
            None => "the agent".into(),
        }
    }

    pub fn default_id(&self) -> &str {
        &self.default
    }

    /// "Ask Claude to fix it" → ("claude", "fix it"). The name must follow "ask"/"use", or open the command with a
    /// comma after it ("Claude, fix it"), so a sentence that merely mentions an agent stays where it was going.
    pub fn named(&self, text: &str) -> Option<(String, String)> {
        let u = units(text);
        let mut i = 0;
        while i < u.len() && FILLER.contains(&u[i].norm.as_str()) {
            i += 1;
        }
        let harness = |k: usize| -> Option<String> {
            let t = u.get(k)?;
            self.names
                .iter()
                .find(|(n, _)| *n == t.norm)
                .map(|(_, id)| id.clone())
        };
        let (id, mut rest) = if matches!(u.get(i).map(|t| t.norm.as_str()), Some("ask" | "use"))
            && let Some(id) = harness(i + 1)
        {
            (id, i + 2)
        } else if let Some(id) = harness(i)
            && u[i].original.ends_with([',', ':', '.', '!', ';'])
        {
            (id, i + 1)
        } else {
            return None;
        };
        if u.get(rest).is_some_and(|t| t.norm == "to") {
            rest += 1;
        }
        let text: String = u[rest..]
            .iter()
            .map(|t| format!("{}{}", t.leading, t.original))
            .collect();
        let text = text.trim().to_string();
        (!text.is_empty()).then_some((id, text))
    }

    /// The harness, text and session for a command, remembered so its follow-up can come back to it.
    pub fn dispatch(&mut self, cmd: &Command) -> Routed {
        let previous = cmd
            .context
            .as_ref()
            .filter(|_| cmd.follow_up)
            .and_then(|job| self.turns.iter().rev().find(|(j, _)| j == job))
            .map(|(_, t)| t.clone())
            .filter(|t| self.specs.contains_key(&t.harness));
        let named = self.named(&cmd.text);
        let (harness, text, session, resume) = match (named, previous) {
            // Naming the agent of this conversation just carries on with it.
            (Some((h, text)), Some(t)) if h == t.harness => (h, text, t.session, true),
            // Naming another agent starts a new conversation there.
            (Some((h, text)), _) => (h, text, new_session(), false),
            (None, Some(t)) => (t.harness, cmd.text.clone(), t.session, true),
            (None, None) => (self.default.clone(), cmd.text.clone(), new_session(), false),
        };
        let mut spec = self.specs[&harness].for_turn(cmd.answer, &session, resume);
        spec.env.extend(self.env.iter().cloned());
        self.turns.push_back((
            cmd.id.clone(),
            Turn {
                harness: harness.clone(),
                session: session.clone(),
            },
        ));
        while self.turns.len() > KEEP {
            self.turns.pop_front();
        }
        Routed {
            harness,
            text,
            session,
            resume,
            spec,
        }
    }
}

fn new_session() -> String {
    uuid::Uuid::new_v4().to_string()
}

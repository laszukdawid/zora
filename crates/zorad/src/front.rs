//! What happens to a command once it is heard. Questions about the jobs and "stop Claude" are answered here,
//! without a model. "…, answer me" goes to the talk agent, which has no tools. An action tries the desktop helper
//! first, in its own slot, and goes to a worker when the helper says it isn't one of its own. Only the person
//! hands work over: a worker command given during a conversation carries what the person heard, decided when it
//! was heard, never a reply they haven't heard yet. Everything Zora says goes through the one voice.

use crate::context::Context;
use crate::cues::{self, Cues, Slots};
use crate::jobs::{JobEvent, JobManager, Lane, Submit};
use crate::platform::{self, Platform};
use crate::status::{self, Control};
use crate::store_thread::StoreHandle;
use crate::talk::{self, Outcome, Talk};
use crate::voice::{Kind, SpokenOutcome, Utterance, Voice};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};
use zora_core::clock::{Ns, now_ns};
use zora_core::config::{Config, DESKTOP_MISS, ProgressUpdates, expand_tilde, seconds};
use zora_core::harness::{HarnessResult, HarnessSpec, spoken};
use zora_core::model::{Command, DiscardReason, ZoraEvent};
use zora_core::route::Router;

/// Where lifecycle events go (the plugins that asked for them).
pub type Notify<'a> = &'a mut dyn FnMut(ZoraEvent);

/// Store records the lanes may hold besides the workers' (2 desktop and 1 talk, waiting or running).
const LANE_RECORDS: usize = 6;
/// Speech heard this recently means someone is talking: Zora waits.
const QUIET: Duration = Duration::from_millis(800);
/// Worker results the talk agent and status still mention.
const RECENT: usize = 5;
const RECENT_FOR: Duration = Duration::from_secs(15 * 60);
/// What a bare "Zora, do it" asks the worker, with the proposal pinned in its brief.
const COMMIT: &str = "Do what Zora proposed last.";

/// What a worker command carries from the conversation, fixed when the command was heard.
#[derive(Clone, Debug, PartialEq)]
enum Carry {
    /// No conversation, or the command continues a worker.
    No,
    /// The person hasn't heard the latest answer yet: "that" could mean either version.
    Wait,
    /// What was said in conversation `talk`, and the answer the person heard last, if nothing came after it.
    Said {
        talk: String,
        said: String,
        proposal: Option<String>,
    },
}

struct Meta {
    text: String,
    harness: String,
    lane: Lane,
    session: Option<String>,
    workspace: String,
    /// A desktop try: the command to pass on when the helper says it isn't one of its own, and what it carries.
    command: Option<(Command, Carry)>,
    started: Option<(Instant, SystemTime)>,
    /// Cached Pi session file path so off-loop progress probes don't rescan the sessions directory.
    session_path: Option<PathBuf>,
    /// True while a `spawn_blocking` progress probe is in flight for this job.
    progress_in_flight: bool,
    last_step_announced: Option<String>,
    last_progress_at: Option<Instant>,
    last_heartbeat_at: Option<Instant>,
}

/// Work descriptor returned by `Front::due_progress_probes` to run off the policy loop.
pub struct ProgressProbe {
    pub job_id: String,
    pub session: Option<String>,
    pub workspace: String,
    pub cached_path: Option<PathBuf>,
    pub since: SystemTime,
}

struct Done {
    at: Instant,
    asked: String,
    agent: String,
    summary: String,
}

pub struct Front {
    pub router: Router,
    pub context: Context,
    pub talk: Talk,
    pub voice: Voice,
    meta: HashMap<String, Meta>,
    recent: VecDeque<Done>,
    speak: bool,
    speak_while_playing: bool,
    block_while_playing: bool,
    cues: Cues,
    progress: ProgressUpdates,
    last_progress_spoken: Option<Instant>,
    /// `(job_id, step)` of the latest allowlisted step currently shown in `status.json`.
    active_step: Option<(String, String)>,
    platform: Option<Platform>,
    talk_on: bool,
    talk_spec: Option<HarnessSpec>,
    talk_timeout: Duration,
    talk_dir: String,
    desk: Option<HarnessSpec>,
    desk_timeout: Duration,
    heard_at: Option<Instant>,
}

impl Front {
    /// `talk_dir`: the empty folder the talk agent runs in. Zora can't see the screen or speak before `reload`.
    pub fn new(config: &Config, talk_dir: &str) -> Front {
        let mut f = Front {
            router: Router::new(config),
            context: Context::new(config, None),
            talk: Talk::new(Duration::from_secs(300)),
            voice: Voice::default(),
            meta: HashMap::new(),
            recent: VecDeque::new(),
            speak: false,
            speak_while_playing: false,
            block_while_playing: true,
            cues: Cues::default(),
            progress: ProgressUpdates::default(),
            last_progress_spoken: None,
            active_step: None,
            platform: None,
            talk_on: false,
            talk_spec: None,
            talk_timeout: Duration::ZERO,
            talk_dir: talk_dir.to_string(),
            desk: None,
            desk_timeout: Duration::ZERO,
            heard_at: None,
        };
        f.apply(&platform::supported(config, None));
        f
    }

    /// New settings including a fresh `zora-platform info` probe (used at startup or when `path` changes).
    pub fn reload(&mut self, config: &Config, jobs: &JobManager) {
        self.platform = Platform::load(config)
            .inspect_err(|e| eprintln!("[zorad] no screen or speech: {e}"))
            .ok();
        self.reload_config(config, jobs);
    }

    /// Live-reloads config without re-probing `zora-platform info` (fast path for toggling `speakReplies`,
    /// events, harnesses, etc.).
    pub fn reload_config(&mut self, config: &Config, jobs: &JobManager) {
        // Agents are only told about what works here.
        let config = &platform::supported(config, self.platform.as_ref());
        self.router.reload(config);
        self.context.reload(config, self.platform.as_ref());
        if let Some(job) = self.apply(config) {
            jobs.cancel(&job);
        }
    }

    pub fn speak_enabled(&self) -> bool {
        self.speak
    }

    pub fn speak_while_playing(&self) -> bool {
        self.speak_while_playing
    }

    pub fn speech_available(&self) -> bool {
        self.platform.as_ref().is_some_and(|p| p.can("say"))
    }

    pub fn active_step(&self) -> Option<&str> {
        self.active_step.as_ref().map(|(_, s)| s.as_str())
    }

    fn clear_active_step_for(&mut self, job_id: &str) {
        if self
            .active_step
            .as_ref()
            .is_some_and(|(jid, _)| jid == job_id)
            || !self
                .meta
                .values()
                .any(|m| m.lane == Lane::Worker && m.started.is_some())
        {
            self.active_step = self.meta.iter().find_map(|(id, m)| {
                (m.lane == Lane::Worker && m.started.is_some())
                    .then(|| {
                        m.last_step_announced
                            .as_ref()
                            .map(|s| (id.clone(), s.clone()))
                    })
                    .flatten()
            });
        }
    }

    /// Returns started worker jobs whose monotonic progress deadline has arrived (at most one in-flight probe
    /// per job). Actual file I/O runs off the policy loop via `spawn_blocking`.
    pub fn due_progress_probes(&mut self, now: Instant) -> Vec<ProgressProbe> {
        if !self.progress.enabled {
            return vec![];
        }
        let first = seconds(self.progress.first_seconds).unwrap_or(Duration::from_secs(12));
        let interval = seconds(self.progress.interval_seconds).unwrap_or(Duration::from_secs(25));
        let mut out = Vec::new();
        for (id, m) in self.meta.iter_mut() {
            if m.lane != Lane::Worker || m.progress_in_flight {
                continue;
            }
            let Some((started_at, started_wall)) = m.started else {
                continue;
            };
            if now.saturating_duration_since(started_at) < first {
                continue;
            }
            if m.last_progress_at
                .is_some_and(|t| now.saturating_duration_since(t) < interval)
            {
                continue;
            }
            m.progress_in_flight = true;
            out.push(ProgressProbe {
                job_id: id.clone(),
                session: m.session.clone(),
                workspace: m.workspace.clone(),
                cached_path: m.session_path.clone(),
                since: started_wall,
            });
        }
        out
    }

    /// Handles an off-loop progress probe result: verifies the job is still active, caches its session path,
    /// updates `active_step`, and enqueues a `jobProgress` or `jobHeartbeat` cue respecting global cadence.
    pub fn on_progress_result(
        &mut self,
        job_id: &str,
        session_path: Option<PathBuf>,
        step: Option<String>,
        now: Instant,
    ) {
        let Some(m) = self.meta.get_mut(job_id) else {
            // Job already finished or was cancelled while the probe ran.
            return;
        };
        m.progress_in_flight = false;
        if !self.progress.enabled {
            return;
        }
        let Some((started_at, _)) = m.started else {
            return;
        };
        if session_path.is_some() {
            m.session_path = session_path;
        }
        let running_for = now.saturating_duration_since(started_at);
        let interval = seconds(self.progress.interval_seconds).unwrap_or(Duration::from_secs(25));
        let heartbeat = seconds(self.progress.heartbeat_seconds).unwrap_or(Duration::from_secs(60));
        let agent = cues::capitalize(&self.router.display(&m.harness));
        let duration = status::spoken_duration(running_for);

        let global_ok = self
            .last_progress_spoken
            .is_none_or(|t| now.saturating_duration_since(t) >= interval);

        if let Some(ref s) = step {
            self.active_step = Some((job_id.to_string(), s.clone()));
            if m.last_step_announced.as_deref() != Some(s.as_str()) {
                if !self.speak {
                    m.last_step_announced = Some(s.clone());
                    m.last_progress_at = Some(now);
                    m.last_heartbeat_at = Some(now);
                    return;
                }
                if !global_ok {
                    // Defer announcement until global cadence allows speech; don't mark announced yet.
                    return;
                }
                m.last_step_announced = Some(s.clone());
                m.last_progress_at = Some(now);
                m.last_heartbeat_at = Some(now);
                if let Some(text) = self.cues.voice(
                    "jobProgress",
                    &Slots {
                        agent: Some(&agent),
                        step: Some(s),
                        duration: Some(&duration),
                        ..Default::default()
                    },
                ) {
                    self.last_progress_spoken = Some(now);
                    self.voice.say_deduped(
                        text,
                        Kind::Progress {
                            job_id: job_id.to_string(),
                        },
                        None,
                        Some(format!("progress:{job_id}:{s}")),
                        interval,
                    );
                }
                return;
            }
        }

        // No new step: check heartbeat deadline.
        let last_hb = m.last_heartbeat_at.unwrap_or(started_at);
        if now.saturating_duration_since(last_hb) >= heartbeat {
            if self.speak && !global_ok {
                return;
            }
            m.last_heartbeat_at = Some(now);
            m.last_progress_at = Some(now);
            if self.speak
                && let Some(text) = self.cues.voice(
                    "jobHeartbeat",
                    &Slots {
                        agent: Some(&agent),
                        duration: Some(&duration),
                        ..Default::default()
                    },
                )
            {
                self.last_progress_spoken = Some(now);
                self.voice.say_deduped(
                    text,
                    Kind::Progress {
                        job_id: job_id.to_string(),
                    },
                    None,
                    Some(format!("heartbeat:{job_id}")),
                    heartbeat,
                );
            }
        } else {
            m.last_progress_at = Some(now);
        }
    }

    /// Returns a talk turn to cancel: talk (or speech) was turned off mid-turn.
    fn apply(&mut self, config: &Config) -> Option<String> {
        self.speak = config.speak_replies;
        self.speak_while_playing = config.speak_while_playing;
        self.block_while_playing = config.voice.block_while_playing;
        self.cues = Cues::from_config(config);
        self.progress = config.progress_updates.clone();
        if !self.progress.enabled {
            self.voice.drop_progress();
            self.active_step = None;
        }
        self.talk_spec = config
            .harnesses
            .get(&config.talk.harness)
            .filter(|_| config.talk.enabled)
            .map(|h| HarnessSpec::talk("talk", h, config, &self.talk_dir));
        self.talk_on = self.speak && self.talk_spec.is_some();
        self.talk_timeout = seconds(config.talk.timeout_seconds).unwrap_or(Duration::from_secs(60));
        self.talk
            .set_idle(seconds(config.talk.idle_seconds).unwrap_or(Duration::from_secs(300)));
        let workspace = config
            .harnesses
            .get(&config.default_harness)
            .map(|h| expand_tilde(&h.workspace))
            .unwrap_or_default();
        self.desk = HarnessSpec::desktop(config, &workspace).map(|mut s| {
            s.env.extend(self.router.env().iter().cloned());
            s
        });
        self.desk_timeout =
            seconds(config.desktop_lane.timeout_seconds).unwrap_or(Duration::from_secs(20));
        if !self.speak {
            // Nothing queued would ever be said, and a talk reply waiting on it would keep the conversation open.
            self.voice.clear();
        }
        if self.talk_on {
            return None;
        }
        self.voice.drop_talk(None);
        self.talk.dismiss()
    }

    /// What is being said may not go on: speech was turned off, or talk was and it is a talk reply.
    pub fn cut_off(&self) -> bool {
        !self.speak || (!self.talk_on && matches!(self.voice.speaking(), Some(Kind::Talk(_))))
    }

    /// The command that speaks the text on its standard input.
    pub fn say_command(&self) -> Option<std::process::Command> {
        self.platform.as_ref()?.command("say").ok()
    }

    /// The command that plays a built-in sound decoration (`zora-platform chime <name>`).
    pub fn chime_command(&self, name: &str) -> Option<std::process::Command> {
        let mut cmd = self.platform.as_ref()?.command("chime").ok()?;
        cmd.arg(name);
        Some(cmd)
    }

    /// The person (or someone) is talking: Zora waits a moment before speaking.
    pub fn heard_now(&mut self) {
        self.heard_at = Some(Instant::now());
    }

    /// The next thing to say, when Zora may speak now; `capturing` while a command is being captured or held.
    pub fn next_utterance(&mut self, capturing: bool) -> Option<Utterance> {
        self.talk.expire();
        if !self.speak {
            return None;
        }
        let quiet = self.heard_at.is_none_or(|t| t.elapsed() >= QUIET);
        self.voice.take(capturing, quiet, now_ns())
    }

    /// Utterance `id` has finished with `outcome`; returns the follow-up window to open: none when it
    /// wasn't heard (failed or skipped due to playback), or when it belongs to a conversation that has ended.
    pub fn spoken(&mut self, id: u64, outcome: SpokenOutcome, now: Ns) -> Option<String> {
        let u = self.voice.done(id, outcome, now)?;
        let ok = outcome == SpokenOutcome::Spoken;
        match u.kind {
            Kind::Talk(turn) => self.talk.said(turn, &u.text, ok),
            // A worker's reply doesn't take the window from a conversation that is still going.
            Kind::Job { .. } if self.talk.live() => return None,
            _ => {}
        }
        u.window
            .filter(|w| ok && self.speak && (!talk::is_talk(w) || w == self.talk.id()))
    }

    fn say(&mut self, text: String, kind: Kind, window: Option<String>) {
        if self.speak {
            self.voice.say(text, kind, window);
        }
    }

    /// Answers the person without a job: said, and shown (the only answer when speech is off).
    fn reply(&mut self, ok: bool, text: &str, window: Option<String>, notify: Notify) {
        self.say(text.to_string(), Kind::Reply, window);
        let id = format!("reply-{}", uuid::Uuid::new_v4());
        notify(if ok {
            ZoraEvent::JobSucceeded {
                id,
                summary: text.into(),
            }
        } else {
            ZoraEvent::JobFailed {
                id,
                reason: text.into(),
            }
        });
    }

    /// The window to reopen after answering `cmd`: the one it came in, else the conversation's.
    fn window_after(&self, cmd: &Command) -> Option<String> {
        if cmd.follow_up {
            cmd.context.clone()
        } else {
            self.talk.live().then(|| self.talk.id().to_string())
        }
    }

    pub fn dispatch(
        &mut self,
        mut cmd: Command,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
    ) {
        if self.block_while_playing && self.platform.as_ref().is_some_and(|p| p.is_playing()) {
            eprintln!("[zorad] discarded id={}: media playing", cmd.id);
            notify(ZoraEvent::CaptureDiscarded {
                reason: DiscardReason::NotOwner,
            });
            return;
        }
        let router = &self.router;
        match status::control(&cmd.text, |w| router.harness_for(w).map(String::from)) {
            Some(Control::Status) => {
                eprintln!("[zorad] route id={} status", cmd.id);
                let (text, idle) = self.status(jobs);
                let window = self.window_after(&cmd);
                if idle {
                    if self.speak
                        && let Some(spoken_text) = self.cues.voice("statusIdle", &Slots::default())
                    {
                        self.voice.say_deduped(
                            spoken_text,
                            Kind::Reply,
                            window,
                            Some("statusIdle".into()),
                            Duration::from_secs(8),
                        );
                    }
                    if self.cues.feedback("statusIdle").notify {
                        let id = format!("reply-{}", uuid::Uuid::new_v4());
                        notify(ZoraEvent::JobSucceeded { id, summary: text });
                    }
                } else {
                    self.reply(true, &text, window, notify);
                }
                return;
            }
            // "…, answer me" never changes anything, stopping included.
            Some(Control::Stop(which)) if !cmd.answer => {
                eprintln!("[zorad] route id={} stop", cmd.id);
                self.stop(which, &cmd, jobs, notify);
                return;
            }
            _ => {}
        }
        // Everything below is decided now, as heard; nothing that happens while the command waits changes it.
        self.talk.expire();
        let ended = cmd.follow_up
            && cmd
                .context
                .as_deref()
                .is_some_and(|c| talk::is_talk(c) && c != self.talk.id());
        if ended {
            // Its window outlived the conversation: "that" points at nothing any more, and even a desktop action
            // ("move that left") could act on the wrong thing. A bare "do it" there is simply nothing.
            eprintln!("[zorad] refused id={}: its conversation ended", cmd.id);
            if cmd.text.is_empty() {
                notify(ZoraEvent::CaptureDiscarded {
                    reason: DiscardReason::Empty,
                });
            } else {
                self.reply(
                    false,
                    "That conversation is over. Say the whole request.",
                    None,
                    notify,
                );
            }
            return;
        }
        let named = self.router.named(&cmd.text).is_some();
        let pinned_worker =
            cmd.follow_up && cmd.context.as_deref().is_some_and(|c| self.router.knows(c));
        if self.talk_on && cmd.answer && !named && !pinned_worker {
            eprintln!("[zorad] route id={} talk", cmd.id);
            if let Some(turn) = self.talk.ask(&cmd.text) {
                // The person moved on before hearing it.
                self.voice.drop_talk(Some(turn));
            }
            self.start_talk(store, jobs, notify);
            return;
        }
        let carry = self.carry(pinned_worker);
        if cmd.text.is_empty() {
            // A bare "Zora, do it" (only a follow-up gets here): in the conversation's own window it hands over
            // what Zora proposed, pinned; anywhere else there is nothing to do.
            let in_talk = cmd.context.as_deref() == Some(self.talk.id());
            match &carry {
                _ if !in_talk => {
                    notify(ZoraEvent::CaptureDiscarded {
                        reason: DiscardReason::Empty,
                    });
                    return;
                }
                Carry::Said {
                    proposal: Some(_), ..
                }
                | Carry::Wait => cmd.text = COMMIT.into(),
                Carry::Said { proposal: None, .. } => {
                    eprintln!("[zorad] route id={} refused: no heard proposal", cmd.id);
                    let window = self.window_after(&cmd);
                    self.reply(
                        false,
                        "There's no answer of mine to hand over. Say what to do.",
                        window,
                        notify,
                    );
                    return;
                }
                Carry::No => {
                    notify(ZoraEvent::CaptureDiscarded {
                        reason: DiscardReason::Empty,
                    });
                    return;
                }
            }
        } else if !cmd.answer && !named && self.try_desk(&cmd, &carry, store, jobs, notify) {
            return;
        }
        self.worker(cmd, carry, store, jobs, notify);
    }

    /// What a worker command heard now would carry from the conversation.
    fn carry(&self, pinned_worker: bool) -> Carry {
        if !self.talk_on || pinned_worker || !self.talk.live() {
            return Carry::No;
        }
        if self.talk.busy() {
            return Carry::Wait;
        }
        match self.talk.discussion() {
            Some(said) => Carry::Said {
                talk: self.talk.id().to_string(),
                said,
                proposal: self.talk.proposal().map(String::from),
            },
            None => Carry::No,
        }
    }

    /// Admission and a store reservation for one job in `lane`.
    fn admit(&self, lane: Lane, store: &StoreHandle, jobs: &JobManager) -> Result<(), Submit> {
        match jobs.admission(lane) {
            // Each admitted command holds a store reservation until its terminal write is stored.
            Submit::Accepted if !store.try_reserve_record(jobs.max_queue() * 2 + LANE_RECORDS) => {
                Err(Submit::QueueFull)
            }
            Submit::Accepted => Ok(()),
            other => Err(other),
        }
    }

    /// The desktop helper gets the first try; false when there is none. A full or closed lane rejects the command:
    /// it doesn't go to a worker without the helper having said it isn't one of its own.
    fn try_desk(
        &mut self,
        cmd: &Command,
        carry: &Carry,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
    ) -> bool {
        let Some(spec) = self.desk.clone() else {
            return false;
        };
        if let Err(why) = self.admit(Lane::Desktop, store, jobs) {
            eprintln!("[zorad] route id={} desktop lane full or closed", cmd.id);
            report(why, jobs, notify);
            return true;
        }
        let id = format!("desk-{}", uuid::Uuid::new_v4());
        let workspace = absolute_workspace(&spec.workspace);
        let (rid, text, ws) = (id.clone(), cmd.text.clone(), workspace.clone());
        store.send_critical(move |s| {
            s.record_command_with_meta(&rid, &text, "desktop", "queued", None, Some(&ws))
        });
        match jobs.submit_to(
            Lane::Desktop,
            Some(self.desk_timeout),
            id.clone(),
            cmd.text.clone(),
            spec,
        ) {
            Submit::Accepted => {
                eprintln!("[zorad] route id={} desktop job={id}", cmd.id);
                self.meta.insert(
                    id,
                    Meta {
                        text: cmd.text.clone(),
                        harness: "desktop".into(),
                        lane: Lane::Desktop,
                        session: None,
                        workspace,
                        command: Some((cmd.clone(), carry.clone())),
                        started: None,
                        session_path: None,
                        progress_in_flight: false,
                        last_step_announced: None,
                        last_progress_at: None,
                        last_heartbeat_at: None,
                    },
                );
            }
            other => {
                store.send_terminal(move |s| {
                    s.finish_command(&id, "rejected", None, "not admitted")
                });
                report(other, jobs, notify);
            }
        }
        true
    }

    fn worker(
        &mut self,
        cmd: Command,
        carry: Carry,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
    ) {
        if carry == Carry::Wait {
            eprintln!(
                "[zorad] held id={}: the latest talk reply wasn't heard yet",
                cmd.id
            );
            let window = self.window_after(&cmd);
            self.reply(
                false,
                "Wait for my answer, then say that again.",
                window,
                notify,
            );
            return;
        }
        if let Err(why) = self.admit(Lane::Worker, store, jobs) {
            report(why, jobs, notify);
            return;
        }
        // The agent is chosen before anything is recorded, so history and the workspace lock see it.
        let routed = self.router.dispatch(&cmd);
        // Reserve the session across DB admission so an interactive `zorad jobs trace` cannot
        // observe an idle session between this check and the queued row commit.
        let session_guard = if routed.resume {
            match crate::os::try_reserve_session(&crate::jobs::sessions_dir(), &routed.session) {
                Ok(guard) => Some(guard),
                Err(crate::os::ReserveError::Busy) => {
                    eprintln!(
                        "[zorad] held id={}: session {} is open interactively",
                        cmd.id, routed.session
                    );
                    store.send_terminal(|_| {});
                    let window = self.window_after(&cmd);
                    self.reply(
                        false,
                        "That session is open interactively. Close it first or start a new request.",
                        window,
                        notify,
                    );
                    return;
                }
                Err(crate::os::ReserveError::Io(why)) => {
                    eprintln!(
                        "[zorad] warning: session reservation unavailable for {}: {why}",
                        routed.session
                    );
                    None
                }
            }
        } else {
            None
        };
        let handing = matches!(carry, Carry::Said { .. });
        eprintln!(
            "[zorad] route id={} harness={} resume={} answer={} followUp={} carry={}",
            cmd.id, routed.harness, routed.resume, cmd.answer, cmd.follow_up, handing
        );
        let workspace = absolute_workspace(&routed.spec.workspace);
        let trace_meta = crate::trace::serialize_job_meta(&routed.spec, &workspace, cmd.answer);
        let (id, text, h, sess, ws, meta_json) = (
            cmd.id.clone(),
            cmd.text.clone(),
            routed.harness.clone(),
            routed.session.clone(),
            workspace.clone(),
            trace_meta,
        );
        store.send_critical(move |s| {
            s.record_command_full(
                &id,
                &text,
                &h,
                "queued",
                Some(&sess),
                Some(&ws),
                Some(&meta_json),
            );
            drop(session_guard);
        });
        let t = Instant::now();
        let mut spec = routed.spec;
        let mut block = self.context.describe(&cmd.id);
        if let Carry::Said { said, proposal, .. } = &carry {
            block = Some(handoff(block, said, proposal.as_deref()));
        }
        let prompt = spec.with_context(&routed.text, block.as_deref());
        if block.is_some() {
            eprintln!(
                "[zorad] context id={} ms={}",
                cmd.id,
                t.elapsed().as_millis()
            );
        }
        match jobs.submit(cmd.id.clone(), prompt, spec) {
            Submit::Accepted => {
                self.context.job_queued(&cmd.id, &cmd.text);
                self.meta.insert(
                    cmd.id.clone(),
                    Meta {
                        text: cmd.text.clone(),
                        harness: routed.harness.clone(),
                        lane: Lane::Worker,
                        session: Some(routed.session),
                        workspace,
                        command: None,
                        started: None,
                        session_path: None,
                        progress_in_flight: false,
                        last_step_announced: None,
                        last_progress_at: None,
                        last_heartbeat_at: None,
                    },
                );
                let agent_cap = cues::capitalize(&self.router.display(&routed.harness));
                let (cue_key, window) = if let Carry::Said { talk, .. } = carry {
                    // The conversation stays open for the next turn, unless it ended while the command waited.
                    let window = (talk == self.talk.id()).then(|| {
                        self.talk.handed_over();
                        talk
                    });
                    ("commandHandedOff", window)
                } else if routed.harness != self.router.default_id() {
                    ("commandHandedOff", None)
                } else {
                    ("commandQueued", None)
                };
                if self.speak {
                    if let Some(ack_text) = self.cues.voice(
                        cue_key,
                        &Slots {
                            agent: Some(&agent_cap),
                            ..Default::default()
                        },
                    ) {
                        self.voice.say_deduped(
                            ack_text,
                            Kind::Ack {
                                job_id: cmd.id.clone(),
                            },
                            window,
                            Some(format!("ack:{}", cmd.id)),
                            Duration::ZERO,
                        );
                    } else if let Some(chime) = self.cues.sound(cue_key) {
                        self.voice.say_chime(
                            chime,
                            Kind::Ack {
                                job_id: cmd.id.clone(),
                            },
                            window,
                            Some(format!("ack:{}", cmd.id)),
                            Duration::ZERO,
                        );
                    }
                }
                notify(ZoraEvent::CommandQueued {
                    id: cmd.id,
                    text: cmd.text,
                    harness: routed.harness,
                });
            }
            other => {
                let id = cmd.id.clone();
                store.send_terminal(move |s| {
                    s.finish_command(&id, "rejected", None, "not admitted")
                });
                report(other, jobs, notify);
            }
        }
    }

    /// Starts the next talk turn if the person said something and no turn is in flight.
    fn start_talk(&mut self, store: &StoreHandle, jobs: &JobManager, notify: Notify) {
        let Some(spec) = self.talk_spec.clone() else {
            return;
        };
        if !self.talk.ready() {
            return;
        }
        if self.admit(Lane::Talk, store, jobs).is_err() {
            self.talk.dismiss();
            self.reply(false, "I can't talk right now.", None, notify);
            return;
        }
        let id = format!("turn-{}", uuid::Uuid::new_v4());
        let snapshot = self.snapshot();
        let Some((turn, prompt, asked)) = self.talk.begin(&id, &snapshot) else {
            // Nothing new to say after all: give the reservation back.
            store.send_terminal(|_| {});
            return;
        };
        let workspace = absolute_workspace(&spec.workspace);
        let (rid, text, ws) = (id.clone(), asked.clone(), workspace.clone());
        store.send_critical(move |s| {
            s.record_command_with_meta(&rid, &text, "talk", "queued", None, Some(&ws))
        });
        match jobs.submit_to(
            Lane::Talk,
            Some(self.talk_timeout),
            id.clone(),
            prompt,
            spec,
        ) {
            Submit::Accepted => {
                eprintln!("[zorad] talk turn={turn} job={id}");
                self.meta.insert(
                    id,
                    Meta {
                        text: asked,
                        harness: "talk".into(),
                        lane: Lane::Talk,
                        session: None,
                        workspace,
                        command: None,
                        started: None,
                        session_path: None,
                        progress_in_flight: false,
                        last_step_announced: None,
                        last_progress_at: None,
                        last_heartbeat_at: None,
                    },
                );
            }
            _ => {
                store.send_terminal(move |s| {
                    s.finish_command(&id, "rejected", None, "not admitted")
                });
                self.talk.dismiss();
                self.reply(false, "I can't talk right now.", None, notify);
            }
        }
    }

    /// What the talk agent is given besides the conversation: the screen and the jobs.
    fn snapshot(&self) -> String {
        let mut s = match self.context.describe("") {
            Some(d) => d,
            None => {
                let mut s = String::from("What Zora knows as the person speaks:\n");
                for m in self.meta.values().filter(|m| m.lane == Lane::Worker) {
                    s += &format!(
                        "- {} is working on \"{}\"\n",
                        self.router.display(&m.harness),
                        clip(&m.text, 160)
                    );
                }
                s
            }
        };
        for d in self.recent.iter().filter(|d| d.at.elapsed() < RECENT_FOR) {
            s += &format!(
                "- {} finished \"{}\" {} ago and said: {}\n",
                d.agent,
                clip(&d.asked, 160),
                status::spoken_duration(d.at.elapsed()),
                clip(&d.summary, 400)
            );
        }
        s
    }

    fn status(&self, jobs: &JobManager) -> (String, bool) {
        let running: Vec<status::Job> = jobs
            .running_jobs()
            .into_iter()
            .filter(|r| r.lane == Lane::Worker)
            .filter_map(|r| {
                let m = self.meta.get(&r.id)?;
                Some(status::Job {
                    agent: self.router.display(&m.harness),
                    asked: m.text.clone(),
                    running_for: r.since.elapsed(),
                    session: m.session.clone().map(|s| (s, m.workspace.clone())),
                    started: m.started.map_or_else(SystemTime::now, |(_, w)| w),
                })
            })
            .collect();
        let waiting = jobs.queued(Lane::Worker).len();
        let last = self
            .recent
            .back()
            .map(|d| (d.asked.as_str(), d.at.elapsed()));
        if running.is_empty() && waiting == 0 && last.is_none() {
            let idle_text = self.cues.feedback("statusIdle").phrase;
            let text = if idle_text.trim().is_empty() {
                "The sky is clear.".into()
            } else {
                idle_text
            };
            return (text, true);
        }
        (status::describe(&running, waiting, last), false)
    }

    /// "Stop Claude", "stop everything": its jobs running and waiting, in one go, so a waiting one can't take the
    /// slot a stopped one frees.
    fn stop(&mut self, which: Option<String>, cmd: &Command, jobs: &JobManager, notify: Notify) {
        let ours = |id: &String| {
            which
                .as_ref()
                .is_none_or(|h| self.meta.get(id).is_some_and(|m| &m.harness == h))
        };
        let mut targets: Vec<String> = jobs.queued(Lane::Worker).into_iter().filter(ours).collect();
        targets.extend(
            jobs.running_jobs()
                .into_iter()
                .filter(|r| r.lane == Lane::Worker)
                .map(|r| r.id)
                .filter(ours),
        );
        let mut held = 0;
        if which.is_none() {
            // A command still with the desktop helper would go on to a worker after the stop: it doesn't. One
            // waiting is dropped; one running finishes its desktop part, if any, and goes no further.
            for m in self.meta.values_mut().filter(|m| m.lane == Lane::Desktop) {
                if m.command.take().is_some() {
                    eprintln!("[zorad] stop: a desktop try won't go on to a worker");
                    held += 1;
                }
            }
            for id in jobs.queued(Lane::Desktop) {
                jobs.cancel(&id);
            }
        }
        if targets.is_empty() && held > 0 {
            let window = self.window_after(cmd);
            // A desktop action already under way still finishes; only what would follow it is stopped.
            self.reply(true, "Nothing more goes on to an agent.", window, notify);
        } else if targets.is_empty() {
            let text = match &which {
                Some(h) => format!("{} isn't running anything.", self.router.display(h)),
                None => "Nothing is running.".into(),
            };
            let window = self.window_after(cmd);
            self.reply(true, &text, window, notify);
        }
        for id in targets {
            eprintln!("[zorad] stop requested by voice id={id}");
            jobs.cancel(&id);
        }
    }

    /// "Stop it, Zora" outside a capture: ends a conversation that is mid-turn, else stops the one running worker.
    /// With several running it asks which.
    pub fn stop_running(&mut self, jobs: &JobManager) {
        if self.talk.busy() {
            if let Some(job) = self.talk.dismiss() {
                jobs.cancel(&job);
            }
            self.voice.drop_talk(None);
            eprintln!("[zorad] conversation dismissed by voice");
            return;
        }
        let workers: Vec<_> = jobs
            .running_jobs()
            .into_iter()
            .filter(|r| r.lane == Lane::Worker)
            .collect();
        match workers.as_slice() {
            [] => {
                if self.talk.live() {
                    self.talk.dismiss();
                    eprintln!("[zorad] conversation dismissed by voice");
                }
            }
            [one] => {
                eprintln!("[zorad] stop requested by voice id={}", one.id);
                jobs.cancel(&one.id);
            }
            many => {
                let list: Vec<String> = many
                    .iter()
                    .filter_map(|r| self.meta.get(&r.id))
                    .map(|m| {
                        format!(
                            "{} on \"{}\"",
                            self.router.display(&m.harness),
                            words(&m.text, 5)
                        )
                    })
                    .collect();
                let text = format!(
                    "{} jobs are running: {}. Say stop and the agent's name, or stop everything.",
                    many.len(),
                    list.join(" and ")
                );
                self.say(text, Kind::Reply, None);
            }
        }
    }

    /// A job event: recorded, reported and, for a finished one, answered. `live` false while shutting down (record
    /// and report only). Returns the follow-up window to open now.
    pub fn job(
        &mut self,
        ev: JobEvent,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
        live: bool,
    ) -> Option<String> {
        match ev {
            JobEvent::Started { id, harness } => {
                if let Some(m) = self.meta.get_mut(&id) {
                    m.started = Some((Instant::now(), SystemTime::now()));
                }
                // Lane jobs too ("desk-…", "turn-…"), so the menu bar shows Zora at work.
                notify(ZoraEvent::JobStarted { id, harness });
                None
            }
            JobEvent::Finished {
                id,
                harness,
                result,
                clean,
            } => {
                let meta = self.meta.remove(&id);
                match meta.as_ref().map_or(Lane::Worker, |m| m.lane) {
                    Lane::Desktop => {
                        self.desk_done(id, meta, result, clean, store, jobs, notify, live)
                    }
                    Lane::Talk => {
                        record(store, &id, &result, clean);
                        self.talk_done(&id, &result, store, jobs, notify, live);
                        None
                    }
                    Lane::Worker => {
                        self.worker_done(id, harness, meta, result, clean, store, notify)
                    }
                }
            }
            JobEvent::Expired { id } => {
                let meta = self.meta.remove(&id);
                self.voice.cancel_job(&id);
                self.clear_active_step_for(&id);
                self.context.job_done(&id);
                let sid = id.clone();
                store.send_terminal(move |s| {
                    s.finish_command(&sid, "expired", None, "waited too long in queue")
                });
                if meta.as_ref().is_some_and(|m| m.lane == Lane::Talk) {
                    let failed = HarnessResult {
                        success: false,
                        exit_code: None,
                        summary: "waited too long".into(),
                    };
                    self.talk_done(&id, &failed, store, jobs, notify, live);
                } else {
                    notify(ZoraEvent::CaptureDiscarded {
                        reason: DiscardReason::Expired,
                    });
                }
                None
            }
            JobEvent::AdmissionClosed { reason } => {
                notify(ZoraEvent::Degraded { reason });
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn desk_done(
        &mut self,
        id: String,
        meta: Option<Meta>,
        result: HarnessResult,
        clean: bool,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
        live: bool,
    ) -> Option<String> {
        let started = meta.as_ref().is_some_and(|m| m.started.is_some());
        let command = meta.and_then(|m| m.command);
        if result.exit_code == Some(DESKTOP_MISS) && clean {
            store.send_terminal(move |s| {
                s.finish_command(&id, "passed", Some(DESKTOP_MISS), "not a desktop command")
            });
            if live && let Some((cmd, carry)) = command {
                eprintln!("[zorad] desktop passed id={} on to a worker", cmd.id);
                self.worker(cmd, carry, store, jobs, notify);
            }
            return None;
        }
        record(store, &id, &result, clean);
        notify(if result.success {
            ZoraEvent::JobSucceeded {
                id: id.clone(),
                summary: result.summary.clone(),
            }
        } else {
            ZoraEvent::JobFailed {
                id: id.clone(),
                reason: result.summary.clone(),
            }
        });
        if !started {
            // Stopped while waiting: nothing happened, nothing to say or follow up.
            return None;
        }
        // The conversation keeps the window; otherwise "Zora, … do it" can follow up on what was just done.
        let window = Some(if self.talk.live() {
            self.talk.id().to_string()
        } else {
            id
        });
        if result.success || !self.speak {
            // It shows on screen: that is the answer.
            return window;
        }
        let text = spoken(&result.summary, false).unwrap_or_else(|| "That failed.".into());
        self.say(text, Kind::Reply, window);
        None
    }

    fn talk_done(
        &mut self,
        id: &str,
        result: &HarnessResult,
        store: &StoreHandle,
        jobs: &JobManager,
        notify: Notify,
        live: bool,
    ) {
        let reply = if result.success {
            spoken(&result.summary, true)
        } else {
            None
        };
        let outcome = if live && self.talk_on {
            self.talk.finished(id, reply)
        } else {
            Outcome::Stale
        };
        let (id, why) = (id.to_string(), clip(&result.summary, 200));
        match outcome {
            Outcome::Stale => notify(ZoraEvent::JobFailed {
                id,
                reason: "cancelled".into(),
            }),
            Outcome::Again => {
                eprintln!("[zorad] talk reply dropped: the person said more");
                self.start_talk(store, jobs, notify);
            }
            Outcome::Speak(turn, text) => {
                // Settled, but the answer itself is only said: shown now, it could be one the person never hears.
                notify(ZoraEvent::JobSucceeded {
                    id,
                    summary: "Answer ready.".into(),
                });
                let window = Some(self.talk.id().to_string());
                self.voice.say(text, Kind::Talk(turn), window);
            }
            Outcome::Failed(turn) => {
                eprintln!("[zorad] talk turn failed: {why}");
                notify(ZoraEvent::JobFailed { id, reason: why });
                let window = Some(self.talk.id().to_string());
                self.voice.say(
                    "Sorry, I couldn't answer that.".into(),
                    Kind::Talk(turn),
                    window,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn worker_done(
        &mut self,
        id: String,
        harness: String,
        meta: Option<Meta>,
        result: HarnessResult,
        clean: bool,
        store: &StoreHandle,
        notify: Notify,
    ) -> Option<String> {
        self.voice.cancel_job(&id);
        self.clear_active_step_for(&id);
        self.context.job_done(&id);
        record(store, &id, &result, clean);
        let agent = self.router.display(&harness);
        let agent_cap = cues::capitalize(&agent);
        let started = meta.as_ref().and_then(|m| m.started);
        // A quick success shows on screen (an app in front, a window moved): that is the reply.
        let quick = started.is_some_and(|(t, _)| t.elapsed() < Duration::from_secs(1));
        if let Some(m) = &meta {
            self.recent.push_back(Done {
                at: Instant::now(),
                asked: m.text.clone(),
                agent: agent.clone(),
                summary: result.summary.clone(),
            });
            while self.recent.len() > RECENT {
                self.recent.pop_front();
            }
        }
        notify(if result.success {
            ZoraEvent::JobSucceeded {
                id: id.clone(),
                summary: result.summary.clone(),
            }
        } else {
            ZoraEvent::JobFailed {
                id: id.clone(),
                reason: result.summary.clone(),
            }
        });
        // A worker's reply doesn't take the window from a conversation that is still going.
        let window = (!self.talk.live()).then(|| id.clone());
        // A job stopped before it started has nothing to say and no session to continue.
        if started.is_none() && !result.success {
            return None;
        }
        if !self.speak || (result.success && quick) {
            return window;
        }
        let cancelled = !result.success && result.summary == "cancelled";
        let others = self
            .meta
            .values()
            .any(|m| m.lane == Lane::Worker && m.started.is_some());
        let text = if cancelled {
            self.cues.voice(
                "jobStopped",
                &Slots {
                    agent: Some(&agent_cap),
                    ..Default::default()
                },
            )
        } else if result.success {
            let summary = spoken(&result.summary, true);
            self.cues
                .voice(
                    "jobSucceeded",
                    &Slots {
                        agent: Some(&agent_cap),
                        summary: summary.as_deref(),
                        ..Default::default()
                    },
                )
                .map(|t| {
                    if self.talk.live() || others || harness != self.router.default_id() {
                        named(&agent, &t, &result)
                    } else {
                        t
                    }
                })
        } else {
            let raw = spoken(&result.summary, false).unwrap_or_else(|| "unknown error".into());
            let reason = raw.strip_prefix("That failed: ").unwrap_or(&raw);
            self.cues
                .voice(
                    "jobFailed",
                    &Slots {
                        agent: Some(&agent_cap),
                        reason: Some(reason),
                        ..Default::default()
                    },
                )
                .map(|t| {
                    if (self.talk.live() || others || harness != self.router.default_id())
                        && !t.to_lowercase().contains(&agent.to_lowercase())
                    {
                        format!("{agent_cap}: {t}")
                    } else {
                        t
                    }
                })
        };
        let Some(text) = text else {
            return window;
        };
        self.voice.say(text, Kind::Job { job_id: id }, window);
        None
    }
}

/// "Claude finished: …", "Claude failed: …", "Claude stopped."
fn named(agent: &str, text: &str, result: &HarnessResult) -> String {
    let mut c = agent.chars();
    let agent: String = c
        .next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default();
    if !result.success && result.summary == "cancelled" {
        format!("{agent} stopped.")
    } else if let Some(why) = text.strip_prefix("That failed: ") {
        format!("{agent} failed: {why}")
    } else if result.success {
        format!("{agent} finished: {text}")
    } else {
        format!("{agent} failed. {text}")
    }
}

/// The conversation, for the worker taking over. Only the command authorizes anything; the rest is background.
fn handoff(block: Option<String>, said: &str, proposal: Option<&str>) -> String {
    let mut s = block.unwrap_or_else(|| "What Zora knows as this command arrives:\n".to_string());
    s += "- The person gave this command during a conversation with Zora. What was said, oldest first (Zora's \
          lines are what the person heard):\n";
    s += said;
    match proposal {
        Some(p) => {
            s += &format!(
                "- What Zora proposed last, as the person heard it (\"that\" or \"it\" in the command means this): \
                 \"{p}\"\n"
            )
        }
        None => {
            s += "- The person's last request in the conversation got no answer they heard: if the command \
                  depends on it, ask instead of acting.\n"
        }
    }
    s += "- Do only what the command asks: asked for a draft, don't send it. If \"that\" could mean more than one \
          thing, or a name more than one person, ask instead of acting. Only the command authorizes anything; \
          the rest of this is background.\n";
    s
}

fn record(store: &StoreHandle, id: &str, result: &HarnessResult, clean: bool) {
    let (sid, summary, code, status) = (
        id.to_string(),
        result.summary.clone(),
        result.exit_code,
        if result.success {
            "succeeded"
        } else {
            "failed"
        },
    );
    // An unverified cleanup is carried explicitly: the job stays non-final for recovery and the manual check,
    // whether or not the earlier "ambiguous" write has landed yet.
    if clean {
        store.send_terminal(move |s| s.finish_command(&sid, status, code, &summary));
    } else {
        store.send_terminal(move |s| s.set_status(&sid, "ambiguous"));
    }
}

fn report(why: Submit, jobs: &JobManager, notify: Notify) {
    match why {
        Submit::Accepted => {}
        Submit::QueueFull => notify(ZoraEvent::CaptureDiscarded {
            reason: DiscardReason::QueueFull,
        }),
        Submit::Closed => {
            let reason = jobs.blocked().unwrap_or_else(|| "shutting down".into());
            notify(ZoraEvent::Degraded {
                reason: format!("command not run: {reason}"),
            });
        }
    }
}

fn clip(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn words(s: &str, n: usize) -> String {
    let w: Vec<&str> = s.split_whitespace().collect();
    if w.len() <= n {
        w.join(" ")
    } else {
        format!("{}…", w[..n].join(" "))
    }
}

/// Resolves relative configured workspaces against the daemon's working directory so persisted
/// `commands.workspace` rows remain valid when inspected from another terminal directory.
fn absolute_workspace(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    std::path::absolute(trimmed)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.to_string())
}

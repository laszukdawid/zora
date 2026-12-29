//! The always-on service: plugins → ordered queue → coordinator → effects (store, notify, sync, dispatch).

use crate::front::Front;
use crate::host::{Connection, Item, PluginSpec, ToPlugin, run_plugin};
use crate::jobs::{JobEvent, JobManager};
use crate::queue::InputQueue;
use crate::store_thread::StoreHandle;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use zora_core::clock::{Ns, now_ns, wall_secs};
use zora_core::config::Config;
use zora_core::coordinator::{Coordinator, Effect, Input};
use zora_core::model::{EventKind, SegmentKind, ZoraEvent};
use zora_core::suppression::DictationSignal;

/// `%LOCALAPPDATA%\Zora\zora.sqlite`; the pause file sits beside it.
#[cfg(windows)]
pub fn database_path() -> PathBuf {
    zora_core::config::windows_dir("LOCALAPPDATA", &["AppData", "Local"])
        .join("Zora")
        .join("zora.sqlite")
}

#[cfg(unix)]
pub fn database_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Zora/zora.sqlite")
    } else {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"));
        state.join("zora/zora.sqlite")
    }
}

/// How long the core waits for every transcript plugin to confirm its microphone is off after a pause.
const PAUSE_CONFIRM: Duration = Duration::from_secs(5);

struct Plugin {
    generation: u64,
    capabilities: Vec<String>,
    tx: mpsc::Sender<String>,
    outstanding: usize,
}

struct Notifier {
    routes: HashMap<String, HashSet<EventKind>>,
    event_notify: HashMap<String, bool>,
    next_id: u64,
}

impl Plugin {
    fn transcript(&self) -> bool {
        self.capabilities.iter().any(|c| c == "transcript")
    }
}

impl Notifier {
    fn new(config: &Config) -> Notifier {
        let mut n = Notifier {
            routes: HashMap::new(),
            event_notify: HashMap::new(),
            next_id: 0,
        };
        n.reload(config);
        n
    }

    fn reload(&mut self, config: &Config) {
        self.routes = config
            .notifications
            .iter()
            .map(|(id, kinds)| {
                let set = if kinds.iter().any(|k| k == "*") {
                    EventKind::ALL.into_iter().collect()
                } else {
                    kinds.iter().filter_map(|k| EventKind::parse(k)).collect()
                };
                (id.clone(), set)
            })
            .collect();
        self.event_notify = zora_core::config::FEEDBACK_EVENTS
            .iter()
            .map(|&k| (k.to_string(), config.event_feedback(k).notify))
            .collect();
    }

    fn event_notify_enabled(&self, event: &ZoraEvent) -> bool {
        let key = match event {
            ZoraEvent::CaptureStarted => "captureStarted",
            ZoraEvent::CommandQueued { .. } => "commandQueued",
            ZoraEvent::JobSucceeded { .. } => "jobSucceeded",
            ZoraEvent::JobFailed { reason, .. } if reason == "cancelled" => "jobStopped",
            ZoraEvent::JobFailed { .. } => "jobFailed",
            ZoraEvent::CaptureDiscarded { .. } => "captureDiscarded",
            ZoraEvent::Degraded { .. } => "degraded",
            ZoraEvent::Started { .. } | ZoraEvent::JobStarted { .. } => return true,
        };
        self.event_notify.get(key).copied().unwrap_or(true)
    }

    fn notify(&mut self, event: &ZoraEvent, plugins: &mut HashMap<String, Plugin>) {
        if self
            .routes
            .get("log")
            .is_some_and(|kinds| kinds.contains(&event.kind()))
        {
            eprintln!("[zorad] {}", event.metadata());
        }
        let (title, body) = event.display();
        // Bound the encoded frame well under the protocol's 64 KiB line limit (JSON escaping can double it).
        let title: String = title.chars().take(200).collect();
        let body: String = body.chars().take(1000).collect();
        let allow_banner = self.event_notify_enabled(event);
        for (id, p) in plugins.iter_mut() {
            let routed = self
                .routes
                .get(id)
                .is_some_and(|kinds| kinds.contains(&event.kind()));
            let has_notify = p.capabilities.iter().any(|c| c == "notify");
            let has_status = p.capabilities.iter().any(|c| c == "status");
            let banner = if allow_banner && routed && has_notify {
                None
            } else if has_status {
                Some(false)
            } else {
                continue;
            };
            if p.outstanding >= 16 {
                continue;
            }
            self.next_id += 1;
            let reason = match event {
                ZoraEvent::CaptureDiscarded { reason } => Some(reason.as_str().to_string()),
                ZoraEvent::JobFailed { reason, .. } if reason == "cancelled" => {
                    Some("cancelled".into())
                }
                _ => None,
            };
            let line = ToPlugin::Notify {
                id: self.next_id,
                kind: event.kind().as_str().into(),
                title: title.clone(),
                body: body.clone(),
                job: event.job_id().map(String::from),
                harness: event.harness().map(String::from),
                banner,
                reason,
            }
            .line();
            if p.tx.try_send(line).is_ok() {
                p.outstanding += 1;
            }
        }
    }
}

pub struct Options {
    pub attached: bool,
    /// Watched for live changes to phrases, wake names and capture limits.
    pub config_path: PathBuf,
}

fn modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn file_stamp(path: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok().map(|t| (t, m.len())))
}

#[derive(Clone, PartialEq)]
struct PushedState {
    speak_replies: bool,
    speech_available: bool,
    active_step: Option<String>,
    voice_commands: String,
    voice_threshold: f32,
    voice_block_while_playing: bool,
    voice_enrolled: bool,
    voice_enrolled_seconds: Option<f64>,
}

impl PushedState {
    fn to_line(&self) -> String {
        ToPlugin::State {
            speak_replies: self.speak_replies,
            speech_available: self.speech_available,
            active_step: self.active_step.clone(),
            voice_commands: self.voice_commands.clone(),
            voice_threshold: ((self.voice_threshold as f64) * 100.0).round() / 100.0,
            voice_block_while_playing: self.voice_block_while_playing,
            voice_enrolled: self.voice_enrolled,
            voice_enrolled_seconds: self.voice_enrolled_seconds,
        }
        .line()
    }
}

pub async fn run(config: Config, opts: Options) -> i32 {
    let store = match StoreHandle::open(&database_path()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("zorad: cannot open store: {e}");
            return 1;
        }
    };
    let (queue, mut rx) = InputQueue::<Item>::new(1024, 4096);
    let queue = Arc::new(queue);
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<JobEvent>();
    let jobs = JobManager::new(
        store.clone(),
        config.search_path(),
        Duration::from_secs_f64(config.jobs.timeout_seconds),
        config.jobs.max_queue,
        Duration::from_secs_f64(config.jobs.max_age_seconds),
        job_tx,
    )
    .with_shell_path();
    {
        // Ask the login shell now, so the first task doesn't wait for it.
        let j = jobs.clone();
        tokio::spawn(async move { drop(j.search_path(false).await) });
        let q = queue.clone();
        tokio::spawn(async move {
            while let Some(ev) = job_rx.recv().await {
                q.force(Item::Job(ev));
            }
        });
    }

    let mut plugins: HashMap<String, Plugin> = HashMap::new();
    let mut notifier = Notifier::new(&config);

    // Recovery happens before admission opens.
    if let Err(reason) = crate::jobs::recover(&store).await {
        jobs.block(reason.clone());
        notifier.notify(&ZoraEvent::Degraded { reason }, &mut plugins);
    }

    // The talk agent runs in an empty folder of Zora's, so no project's files reach it.
    let talk_dir = database_path().with_file_name("talk");
    if let Err(e) = zora_core::config::create_private_dir(&talk_dir) {
        eprintln!("[zorad] cannot create {}: {e}", talk_dir.display());
    }
    let mut front = Front::new(&config, &talk_dir.to_string_lossy());
    // The tools a job runs (`zorad screenshot`) read the config this daemon runs on.
    // Absolute: jobs run in their own workspace.
    let config_abs =
        std::path::absolute(&opts.config_path).unwrap_or_else(|_| opts.config_path.clone());
    front
        .router
        .set_env("ZORA_CONFIG", &config_abs.to_string_lossy());
    front.reload(&config, &jobs);
    let mut coordinator = Coordinator::new(&config, now_ns());
    let no_monitor = config.dictation.monitor == "none";
    if no_monitor {
        let now = now_ns();
        let _ = coordinator.handle(
            Input::Dictation(DictationSignal::Health {
                healthy: true,
                at: now,
            }),
            now,
        );
    }

    // Listening on/off (paused state survives restarts).
    let pause_path = crate::pause::path();
    let mut listen = crate::pause::read(&pause_path, crate::pause::wall_now());
    // Speech that started before the last resume was heard while paused, however late it arrives.
    let mut listening_since: Ns = Ns::MIN;
    let mut listen_state = crate::pause::ListenState {
        listen,
        turn: 0,
        confirmed: None,
    };
    let (listen_tx, listen_rx) = tokio::sync::watch::channel(listen_state);
    // What the current pause still waits on before it counts as confirmed.
    let mut tracker = crate::pause::PauseTracker::default();
    if !listen.listening {
        eprintln!("[zorad] starting paused");
        // No plugin is up yet: wait the whole deadline for them to connect and confirm.
        tracker.pause(Instant::now() + PAUSE_CONFIRM, false, []);
    }

    // Plugins.
    // On macOS the app is the "macos" plugin (attached); any other configured plugin is spawned beside it but may
    // only notify, so the app stays the one source of transcript and dictation.
    let mut specs: Vec<PluginSpec> = Vec::new();
    if opts.attached {
        let mut cfg = config
            .plugins
            .get("macos")
            .map(|p| p.config.clone())
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = cfg.as_object_mut() {
            obj.entry("locale").or_insert(json!(config.locale));
            obj.entry("speechDetector")
                .or_insert(json!(config.speech_detector));
            obj.entry("bundleIDs")
                .or_insert(json!(config.dictation.bundle_ids));
        }
        specs.push(PluginSpec {
            id: "macos".into(),
            connection: Connection::Attached,
            config: cfg,
            listen: listen_rx.clone(),
            allowed: None,
        });
    }
    specs.extend(
        config
            .plugins
            .iter()
            .filter(|(id, p)| !p.command.is_empty() && !(opts.attached && id.as_str() == "macos"))
            .map(|(id, p)| {
                let mut cfg = p.config.clone();
                if let Some(obj) = cfg.as_object_mut() {
                    obj.entry("locale").or_insert(json!(config.locale));
                    let apps = if cfg!(windows) {
                        &config.dictation.windows_apps
                    } else {
                        &config.dictation.linux_apps
                    };
                    obj.entry("apps").or_insert(json!(apps));
                    if cfg!(windows) {
                        obj.entry("windowsExperimental")
                            .or_insert(json!(config.dictation.windows_experimental));
                    }
                }
                PluginSpec {
                    id: id.clone(),
                    connection: Connection::Spawn(p.command.clone()),
                    config: cfg,
                    listen: listen_rx.clone(),
                    allowed: opts.attached.then(|| vec!["notify", "status"]),
                }
            }),
    );
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut plugin_tasks = Vec::new();
    for (i, spec) in specs.into_iter().enumerate() {
        plugin_tasks.push(tokio::spawn(run_plugin(
            spec,
            queue.clone(),
            (i as u64 + 1) * 1_000_000,
            stop_rx.clone(),
        )));
    }

    // Ticker and signals.
    {
        let q = queue.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                let _ = q.send(Item::Core(Input::Tick));
            }
        });
    }
    {
        let q = queue.clone();
        crate::os::on_shutdown(move || q.force(Item::Shutdown));
    }

    notifier.notify(
        &ZoraEvent::Started {
            dry_run: config.dry_run,
        },
        &mut plugins,
    );
    let retention = config.retention_hours * 3600.0;
    let mut applied_config = config.clone();
    let voice_profile_path = zora_core::config::voice_profile_path();
    let mut voice_profile_stamp = file_stamp(&voice_profile_path);
    let mut voice_profile = zora_core::config::read_voice_profile_summary(&voice_profile_path);
    let mut last_maintenance = Instant::now();
    // None: the first check always reloads, so a save between the startup read and here is never missed.
    let mut config_mtime = None;
    let mut last_config_check = Instant::now();
    let mut last_pause_check = Instant::now();
    let mut last_progress_check = Instant::now();
    let mut last_pushed_state: Option<PushedState> = None;
    let failure_check = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut notices: HashMap<String, Instant> = HashMap::new();
    let mut shutting_down: Option<(Instant, HashSet<String>)> = None;
    let mut exit_code = 0;
    // What Zora is saying now, to cut it off.
    let mut speech: Option<(u64, tokio::task::AbortHandle)> = None;

    loop {
        let item = if let Some((deadline, waiting)) = &shutting_down {
            if waiting.is_empty() || Instant::now() >= *deadline {
                break;
            }
            match tokio::time::timeout_at((*deadline).into(), rx.recv()).await {
                Ok(Some(i)) => i,
                _ => break,
            }
        } else {
            match rx.recv().await {
                Some(i) => i,
                None => break,
            }
        };
        queue.consumed(&item);
        let now = now_ns();
        // Pause is applied before the item, so speech arriving with a due pause is already dropped.
        if last_pause_check.elapsed() >= Duration::from_secs(1) {
            last_pause_check = Instant::now();
            jobs.cancel_marked_queued();
            let next = crate::pause::read(&pause_path, crate::pause::wall_now());
            if next != listen && shutting_down.is_none() {
                if !next.listening {
                    // Anything half-heard is forgotten: an open capture ends here.
                    for fx in coordinator.handle(Input::Gap, now) {
                        execute(
                            fx,
                            now,
                            no_monitor,
                            &store,
                            &jobs,
                            &mut front,
                            &queue,
                            &mut notifier,
                            &mut plugins,
                        );
                    }
                }
                eprintln!(
                    "[zorad] listening {}",
                    if next.listening { "resumed" } else { "paused" }
                );
                if next.listening {
                    listening_since = now_ns();
                }
                if next.listening != listen.listening {
                    listen_state.turn += 1;
                    listen_state.confirmed = None;
                    if next.listening {
                        tracker.resume();
                    } else {
                        tracker.pause(
                            Instant::now() + PAUSE_CONFIRM,
                            true,
                            plugins
                                .iter()
                                .filter(|(_, p)| p.transcript())
                                .map(|(id, _)| id.clone()),
                        );
                    }
                }
                listen = next;
                listen_state.listen = listen;
                let _ = listen_tx.send(listen_state);
            }
        }
        let effects = match item {
            // While paused nothing heard is kept or matched, including results the plugin finalizes late.
            Item::Core(Input::Segment(_)) if !listen.listening => vec![],
            // Zora's own voice, picked up by the microphone: neither stored nor matched, however late it arrives.
            Item::Core(Input::Segment(s)) if front.voice.own(s.start, s.end) => {
                eprintln!("[zorad] own voice dropped chars={}", s.text.chars().count());
                vec![]
            }
            Item::Partial { text, turn } => {
                if listen.listening && turn == listen_state.turn && !front.voice.echoing(now) {
                    front.heard_now();
                    coordinator.handle(Input::Partial { text }, now)
                } else {
                    vec![]
                }
            }
            Item::Mic { id, turn, open } => {
                if turn == listen_state.turn && !listen.listening {
                    if open {
                        tracker.opened(&id, Instant::now());
                    } else {
                        tracker.closed(&id);
                    }
                }
                vec![]
            }
            Item::Core(Input::Segment(s)) if s.start < listening_since => vec![],
            Item::Core(Input::FollowUp { context }) => follow_up(&mut coordinator, context, now),
            Item::Spoken { id, outcome } => {
                if speech.as_ref().is_some_and(|(s, _)| *s == id) {
                    speech = None;
                }
                if outcome == crate::voice::SpokenOutcome::SkippedPlaying {
                    eprintln!("[zorad] skipped saying id={id} (media playing)");
                }
                match front.spoken(id, outcome, now_ns()) {
                    Some(context) => follow_up(&mut coordinator, context, now),
                    None => vec![],
                }
            }
            Item::ProgressResult {
                job_id,
                session_path,
                step,
            } => {
                front.on_progress_result(&job_id, session_path, step, Instant::now());
                vec![]
            }
            Item::Core(Input::Segment(s)) => {
                front.heard_now();
                coordinator.handle(Input::Segment(s), now)
            }
            // When `dictation.monitor` is `"none"`, ignore stray dictation signals from plugins so monitor mode
            // has one authority.
            Item::Core(Input::Dictation(_)) if no_monitor => vec![],
            Item::Core(input) => coordinator.handle(input, now),
            Item::Loss => coordinator.handle(Input::Gap, now),
            Item::PluginUp {
                id,
                generation,
                capabilities,
                tx,
            } => {
                if capabilities.iter().any(|c| c == "transcript") {
                    tracker.up(&id, Instant::now() + PAUSE_CONFIRM);
                }
                if capabilities.iter().any(|c| c == "status") {
                    let state_line = PushedState {
                        speak_replies: front.speak_enabled(),
                        speech_available: front.speech_available(),
                        active_step: front.active_step().map(String::from),
                        voice_commands: applied_config.voice.commands.clone(),
                        voice_threshold: applied_config.voice.threshold,
                        voice_block_while_playing: applied_config.voice.block_while_playing,
                        voice_enrolled: voice_profile.is_some(),
                        voice_enrolled_seconds: voice_profile.as_ref().map(|p| p.seconds),
                    }
                    .to_line();
                    let _ = tx.try_send(state_line);
                }
                plugins.insert(
                    id,
                    Plugin {
                        generation,
                        capabilities,
                        tx,
                        outstanding: 0,
                    },
                );
                vec![]
            }
            Item::PluginDown {
                id,
                generation,
                reaped,
                may_record,
            } => {
                if plugins.get(&id).is_some_and(|p| p.generation == generation) {
                    plugins.remove(&id);
                }
                tracker.down(&id, generation, reaped, may_record);
                if let Some((_, waiting)) = &mut shutting_down {
                    waiting.remove(&id);
                }
                vec![]
            }
            Item::Reaped { id, generation } => {
                tracker.reaped(&id, generation);
                vec![]
            }
            Item::PluginStopped { id } => {
                if let Some((_, waiting)) = &mut shutting_down {
                    waiting.remove(&id);
                }
                vec![]
            }
            Item::Ack { id } => {
                if let Some(p) = plugins.get_mut(&id) {
                    p.outstanding = p.outstanding.saturating_sub(1);
                }
                vec![]
            }
            Item::Notice(text) => {
                let due = notices
                    .get(&text)
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(600));
                if due {
                    notices.insert(text.clone(), Instant::now());
                    notifier.notify(&ZoraEvent::Degraded { reason: text }, &mut plugins);
                }
                vec![]
            }
            Item::Job(ev) => {
                let mut notify = |e: ZoraEvent| notifier.notify(&e, &mut plugins);
                // While shutting down a job's end is recorded and reported, but nothing new starts or is said.
                let live = shutting_down.is_none();
                match front.job(ev, &store, &jobs, &mut notify, live) {
                    Some(context) => follow_up(&mut coordinator, context, now),
                    None => vec![],
                }
            }
            stop @ (Item::Shutdown | Item::Restart) => {
                if matches!(stop, Item::Restart) {
                    exit_code = 3;
                }
                if shutting_down.is_none() {
                    // Close admission first, while dictation monitoring still runs.
                    coordinator.shutdown();
                    jobs.close();
                    let mut waiting = HashSet::new();
                    for (id, p) in &plugins {
                        let _ = p.tx.try_send(ToPlugin::Stop.line());
                        waiting.insert(id.clone());
                    }
                    shutting_down = Some((Instant::now() + Duration::from_secs(5), waiting));
                }
                vec![]
            }
        };
        if !listen.listening
            && let Some((confirmed, report)) = tracker.evaluate(Instant::now())
        {
            for reason in report {
                notifier.notify(&ZoraEvent::Degraded { reason }, &mut plugins);
            }
            eprintln!(
                "[zorad] pause confirmed={}",
                confirmed.map_or("pending".into(), |c| c.to_string())
            );
            listen_state.confirmed = confirmed;
            let _ = listen_tx.send(listen_state);
        }
        for fx in effects {
            execute(
                fx,
                now,
                no_monitor,
                &store,
                &jobs,
                &mut front,
                &queue,
                &mut notifier,
                &mut plugins,
            );
        }
        // Live reload of phrases, wake names, capture limits, speech/events and routes (field-scoped so toggling
        // `speakReplies` never wipes an open follow-up window or synchronously re-probes `zora-platform info`).
        if last_config_check.elapsed() >= Duration::from_secs(1) {
            last_config_check = Instant::now();
            let v_stamp = file_stamp(&voice_profile_path);
            if v_stamp != voice_profile_stamp {
                voice_profile_stamp = v_stamp;
                voice_profile = zora_core::config::read_voice_profile_summary(&voice_profile_path);
            }
            let m = modified(&opts.config_path);
            if m != config_mtime {
                config_mtime = m;
                match Config::load(&opts.config_path) {
                    Ok(mut new) => {
                        new.dry_run = config.dry_run;
                        let problems = new.validate();
                        if problems.is_empty() {
                            if new.detector_config() != applied_config.detector_config() {
                                coordinator.reload_detector(new.detector_config());
                            }
                            if new.voice != applied_config.voice {
                                coordinator.reload_voice(new.voice.clone());
                            }
                            if new.notifications != applied_config.notifications
                                || new.events != applied_config.events
                            {
                                notifier.reload(&new);
                            }
                            // Jobs already queued keep the harness they were submitted with.
                            if new.path != applied_config.path {
                                front.reload(&new, &jobs);
                            } else {
                                front.reload_config(&new, &jobs);
                            }
                            applied_config = new;
                            eprintln!(
                                "[zorad] config reloaded: wake names {:?} speakReplies={}",
                                applied_config.wake_names,
                                front.speak_enabled()
                            );
                        } else {
                            notifier.notify(
                                &ZoraEvent::Degraded {
                                    reason: format!("config not applied: {}", problems.join("; ")),
                                },
                                &mut plugins,
                            );
                        }
                    }
                    Err(e) => notifier.notify(
                        &ZoraEvent::Degraded {
                            reason: format!("config not applied: {e}"),
                        },
                        &mut plugins,
                    ),
                }
            }
        }
        // Off-loop periodic progress probes for started worker jobs (rate-limited to once per second so
        // hold-back/sync wake ticks never trigger extra filesystem scans).
        if shutting_down.is_none() && last_progress_check.elapsed() >= Duration::from_secs(1) {
            last_progress_check = Instant::now();
            for probe in front.due_progress_probes(last_progress_check) {
                let q = queue.clone();
                tokio::spawn(async move {
                    let (session_path, step) = if let Some(session) = probe.session {
                        let ws = probe.workspace;
                        let cached = probe.cached_path;
                        let since = probe.since;
                        tokio::task::spawn_blocking(move || {
                            crate::status::probe_step(&session, &ws, cached, since)
                        })
                        .await
                        .unwrap_or((None, None))
                    } else {
                        (None, None)
                    };
                    q.force(Item::ProgressResult {
                        job_id: probe.job_id,
                        session_path,
                        step,
                    });
                });
            }
        }
        // Push coalescible daemon state snapshot to `status`-capable plugins whenever applied speech,
        // voice-ID state, or the active step changes.
        let current_state = PushedState {
            speak_replies: front.speak_enabled(),
            speech_available: front.speech_available(),
            active_step: front.active_step().map(String::from),
            voice_commands: applied_config.voice.commands.clone(),
            voice_threshold: applied_config.voice.threshold,
            voice_block_while_playing: applied_config.voice.block_while_playing,
            voice_enrolled: voice_profile.is_some(),
            voice_enrolled_seconds: voice_profile.as_ref().map(|p| p.seconds),
        };
        if shutting_down.is_none() && last_pushed_state.as_ref() != Some(&current_state) {
            let line = current_state.to_line();
            let mut all_sent = true;
            for p in plugins.values() {
                if p.capabilities.iter().any(|c| c == "status")
                    && p.tx.try_send(line.clone()).is_err()
                {
                    all_sent = false;
                }
            }
            if all_sent {
                last_pushed_state = Some(current_state);
            }
        }
        // One voice, after any config reload so new settings apply first: say the next thing once nobody is
        // mid-command or dictating (dictation would type it), then listen for the next turn, so Zora's own voice
        // can't start one. Dictation starting, speech or talk turned off, or shutdown cuts Zora off. Without a
        // healthy dictation monitor it waits (with `dictation.monitor: none` the core reports one as healthy).
        let dictating = coordinator.suppression().is_dictating();
        let unobserved = !coordinator.suppression().healthy();
        if (dictating || unobserved || shutting_down.is_some() || front.cut_off())
            && let Some((id, task)) = speech.take_if(|(_, t)| !t.is_finished())
        {
            task.abort();
            eprintln!("[zorad] stopped saying id={id}");
            // Not heard: it opens no window and doesn't enter the conversation.
            front.spoken(id, crate::voice::SpokenOutcome::Failed, now_ns());
        }
        let busy = coordinator.is_capturing()
            || coordinator.pending_count() > 0
            || dictating
            || unobserved;
        if shutting_down.is_none()
            && let Some(u) = front.next_utterance(busy)
        {
            let (q, id, text, chime) = (queue.clone(), u.id, u.text, u.chime);
            let mut command = match &chime {
                Some(name) => front.chime_command(name),
                None => front.say_command(),
            };
            if let Some(c) = command.as_mut() {
                if !front.speak_while_playing() {
                    c.env("ZORA_SKIP_IF_PLAYING", "1");
                }
                // Only cache fixed acknowledgment cues; never cache private talk or dynamic worker replies.
                if chime.is_none() && matches!(u.kind, crate::voice::Kind::Ack { .. }) {
                    c.env("ZORA_TTS_CACHE", "1");
                }
            }
            if let Some(ref name) = chime {
                eprintln!("[zorad] chiming id={id} sound={name}");
            } else {
                eprintln!("[zorad] saying id={id} chars={}", text.chars().count());
            }
            let task = tokio::spawn(async move {
                let outcome = match command {
                    Some(c) => say(c, &text).await,
                    None => crate::voice::SpokenOutcome::Failed,
                };
                q.force(Item::Spoken { id, outcome });
            });
            speech = Some((id, task.abort_handle()));
        }
        if last_maintenance.elapsed() >= Duration::from_secs(60) {
            last_maintenance = Instant::now();
            store.send(move |s| {
                s.maintenance(retention);
                if let Ok(ids) = s.command_ids() {
                    crate::jobs::prune_traces(&ids);
                }
            });
            let dropped = store.take_dropped();
            if dropped > 0 {
                notifier.notify(
                    &ZoraEvent::Degraded {
                        reason: format!("transcript store fell behind; {dropped} writes dropped"),
                    },
                    &mut plugins,
                );
            }
            // Never await the store in the policy loop: a stalled disk must not delay shutdown. The result comes
            // back through the ordered queue; at most one check is outstanding.
            if !failure_check.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let (st, q, flag) = (store.clone(), queue.clone(), failure_check.clone());
                tokio::spawn(async move {
                    if let Some(Some(failure)) = st.call(|s| s.take_failure()).await {
                        q.force(Item::Notice(failure));
                    }
                    flag.store(false, std::sync::atomic::Ordering::Release);
                });
            }
        } else {
            store.send(|s| s.flush_if_due());
        }
    }

    // Plugins: end their sessions and reap their process groups before exiting.
    let _ = stop_tx.send(true);
    for task in plugin_tasks {
        if tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .is_err()
        {
            // Plugin cleanup is bounded (TERM, grace, KILL, verify); exceeding this is a failure, not success.
            eprintln!("[zorad] plugin cleanup did not finish");
            exit_code = 1;
        }
    }
    // Drain: jobs cancelled and reaped, then final flush.
    jobs.close();
    jobs.drain(Duration::from_secs(8)).await;
    while let Ok(item) = rx.try_recv() {
        if let Item::Job(ev) = item {
            let mut notify = |e: ZoraEvent| notifier.notify(&e, &mut plugins);
            front.job(ev, &store, &jobs, &mut notify, false);
        }
    }
    // Bounded: a stalled disk must not hold the process hostage; it is reported as a failed exit.
    match tokio::time::timeout(Duration::from_secs(10), store.call(|s| s.flush())).await {
        Ok(Some(Ok(()))) => {}
        Ok(Some(Err(e))) => {
            eprintln!("[zorad] final flush failed: {e}");
            return 1;
        }
        _ => {
            eprintln!("[zorad] final flush did not complete");
            return 1;
        }
    }
    exit_code
}

#[allow(clippy::too_many_arguments)]
fn execute(
    fx: Effect,
    now: Ns,
    no_monitor: bool,
    store: &StoreHandle,
    jobs: &JobManager,
    front: &mut Front,
    queue: &Arc<InputQueue<Item>>,
    notifier: &mut Notifier,
    plugins: &mut HashMap<String, Plugin>,
) {
    match fx {
        Effect::Store {
            segment,
            kind,
            speaker,
        } => {
            if kind == SegmentKind::Speech {
                front
                    .context
                    .heard(speaker, segment.start, segment.end, &segment.text);
            }
            let (s, e) = (wall_secs(segment.start, now), wall_secs(segment.end, now));
            store.send(move |st| {
                st.append(
                    segment.session,
                    s,
                    e,
                    &segment.text,
                    kind.as_str(),
                    speaker.as_str(),
                )
            });
        }
        Effect::Retag { from, to } => {
            front.context.retag(from, to);
            let (f, t) = (wall_secs(from, now), wall_secs(to, now));
            store.send(move |st| st.retag_dictation(f, t));
        }
        Effect::Notify(ev) => notifier.notify(&ev, plugins),
        Effect::Wake(delay) => {
            let q = queue.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_nanos(delay.max(0) as u64)).await;
                let _ = q.send(Item::Core(Input::Tick));
            });
        }
        Effect::Sync { id, cutoff } => {
            if no_monitor {
                queue.force(Item::Core(Input::Synced {
                    id,
                    at: now_ns().max(cutoff),
                    healthy: true,
                    capturing: false,
                }));
            } else if let Some(p) = plugins
                .values()
                .find(|p| p.capabilities.iter().any(|c| c == "dictation"))
            {
                // If this fails the coordinator's sync deadline discards the command.
                let _ = p.tx.try_send(
                    ToPlugin::Sync {
                        id,
                        cutoff_ns: cutoff,
                    }
                    .line(),
                );
            }
        }
        Effect::StopRunning => front.stop_running(jobs),
        Effect::Dispatch(cmd) => {
            let mut notify = |e: ZoraEvent| notifier.notify(&e, plugins);
            front.dispatch(cmd, store, jobs, &mut notify);
        }
    }
}

/// Exit code returned by `zora-platform say` when `ZORA_SKIP_IF_PLAYING=1` and external audio is active.
const EXIT_SKIPPED_PLAYING: i32 = 75;

/// Says `text` with `command` (`zora-platform say`), the text on standard input so it can't be taken for an option.
/// Returns whether it played cleanly, was skipped due to active playback, or failed/timed out.
async fn say(command: std::process::Command, text: &str) -> crate::voice::SpokenOutcome {
    use crate::voice::SpokenOutcome;
    use tokio::io::AsyncWriteExt;
    let child = tokio::process::Command::from(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else {
        return SpokenOutcome::Failed;
    };
    let stdin = child.stdin.take();
    let run = async move {
        let Some(mut stdin) = stdin else {
            return SpokenOutcome::Failed;
        };
        let written =
            stdin.write_all(text.as_bytes()).await.is_ok() && stdin.shutdown().await.is_ok();
        drop(stdin);
        match child.wait().await {
            Ok(status) if status.code() == Some(EXIT_SKIPPED_PLAYING) => {
                SpokenOutcome::SkippedPlaying
            }
            Ok(status) if written && status.success() => SpokenOutcome::Spoken,
            _ => SpokenOutcome::Failed,
        }
    };
    tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .unwrap_or(SpokenOutcome::Failed)
}

/// Opens the follow-up window for the job `context`, whose reply was just given.
fn follow_up(coordinator: &mut Coordinator, context: String, now: Ns) -> Vec<Effect> {
    let fx = coordinator.handle(Input::FollowUp { context }, now);
    eprintln!(
        "[zorad] follow-up window open={}",
        coordinator.follow_up_open()
    );
    fx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn make_plugin(caps: &[&str]) -> (Plugin, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(16);
        let plugin = Plugin {
            generation: 1,
            capabilities: caps.iter().map(|s| s.to_string()).collect(),
            tx,
            outstanding: 0,
        };
        (plugin, rx)
    }

    #[test]
    fn status_plugin_receives_unrouted_events_without_banner() {
        let mut config = Config::default();
        config.notifications.clear();
        config.notifications.insert(
            "desktop".into(),
            vec!["commandQueued".into(), "jobSucceeded".into()],
        );
        config
            .notifications
            .insert("hook".into(), vec!["jobSucceeded".into()]);

        let mut notifier = Notifier::new(&config);
        let (desktop, mut desktop_rx) = make_plugin(&["notify", "status"]);
        let (hook, mut hook_rx) = make_plugin(&["notify"]);
        let (status_only, mut status_rx) = make_plugin(&["status"]);
        let (mic, mut mic_rx) = make_plugin(&["transcript"]);
        let mut plugins = HashMap::from([
            ("desktop".into(), desktop),
            ("hook".into(), hook),
            ("status_only".into(), status_only),
            ("mic".into(), mic),
        ]);

        // Unrouted for desktop and hook: desktop + status_only get banner: false; hook + mic get nothing.
        notifier.notify(&ZoraEvent::CaptureStarted, &mut plugins);
        let d: Value = serde_json::from_str(&desktop_rx.try_recv().unwrap()).unwrap();
        assert_eq!(d["kind"], "captureStarted");
        assert_eq!(d["banner"], false);
        let s: Value = serde_json::from_str(&status_rx.try_recv().unwrap()).unwrap();
        assert_eq!(s["kind"], "captureStarted");
        assert_eq!(s["banner"], false);
        assert!(hook_rx.try_recv().is_err());
        assert!(mic_rx.try_recv().is_err());

        // Routed for desktop and hook: both get notify with banner omitted; status_only still gets banner: false.
        notifier.notify(
            &ZoraEvent::JobSucceeded {
                id: "j1".into(),
                summary: "done".into(),
            },
            &mut plugins,
        );
        let d: Value = serde_json::from_str(&desktop_rx.try_recv().unwrap()).unwrap();
        assert_eq!(d["kind"], "jobSucceeded");
        assert!(d.get("banner").is_none());
        let h: Value = serde_json::from_str(&hook_rx.try_recv().unwrap()).unwrap();
        assert_eq!(h["kind"], "jobSucceeded");
        assert!(h.get("banner").is_none());
        let s: Value = serde_json::from_str(&status_rx.try_recv().unwrap()).unwrap();
        assert_eq!(s["kind"], "jobSucceeded");
        assert_eq!(s["banner"], false);
        assert!(mic_rx.try_recv().is_err());
    }
}

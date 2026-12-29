//! Core side of job execution: bounded per-workspace queue, guard supervision, durable ownership, recovery.

use crate::guard::{CoreMsg, GuardMsg, JobSpec};
use crate::os;
use crate::store_thread::StoreHandle;
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};
use zora_core::config::PATH_SEPARATOR;
use zora_core::harness::{HarnessResult, HarnessSpec, resolve_command};

#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    Started {
        id: String,
        harness: String,
    },
    Finished {
        id: String,
        harness: String,
        result: HarnessResult,
        /// False when the job's process group could not be verified empty; the job must stay non-final.
        clean: bool,
    },
    Expired {
        id: String,
    },
    /// Cleanup could not be verified; admission is closed until a manual check.
    AdmissionClosed {
        reason: String,
    },
}

/// Where a job runs. Workers take turns per workspace; the desktop helper and the talk agent each have their own
/// slot, so neither waits behind a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    Worker,
    Desktop,
    Talk,
}

impl Lane {
    /// How many jobs may wait in this lane; workers use `jobs.maxQueue`.
    fn room(self) -> Option<usize> {
        match self {
            Lane::Worker => None,
            Lane::Desktop => Some(2),
            Lane::Talk => Some(1),
        }
    }
}

#[derive(Clone)]
pub struct Job {
    pub id: String,
    pub prompt: String,
    pub spec: HarnessSpec,
    pub lane: Lane,
    /// None: `jobs.timeoutSeconds`.
    pub timeout: Option<Duration>,
    queued_at: Instant,
}

impl Job {
    /// What it holds while it runs: a worker its workspace, a lane its own slot.
    fn slot(&self) -> String {
        match self.lane {
            Lane::Worker => self.spec.workspace.clone(),
            Lane::Desktop => "\0desktop".into(),
            Lane::Talk => "\0talk".into(),
        }
    }
}

/// A job that has started and not finished.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub id: String,
    pub lane: Lane,
    pub since: Instant,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    busy: HashSet<String>,
    cancels: HashMap<String, mpsc::UnboundedSender<()>>,
    /// Running jobs in start order, for "stop the latest" and status.
    started: Vec<Running>,
    closed: bool,
    blocked: Option<String>,
}

#[derive(Clone)]
pub struct JobManager {
    state: Arc<Mutex<State>>,
    events: mpsc::UnboundedSender<JobEvent>,
    store: StoreHandle,
    search_path: Vec<String>,
    /// The login shell's folders, added after `search_path`; `None` leaves them out (tests).
    shell_path: Option<Arc<tokio::sync::Mutex<Option<Vec<String>>>>>,
    timeout: Duration,
    max_queue: usize,
    max_age: Duration,
    kill_grace: Duration,
}

pub enum Submit {
    Accepted,
    QueueFull,
    Closed,
}

impl JobManager {
    pub fn new(
        store: StoreHandle,
        search_path: Vec<String>,
        timeout: Duration,
        max_queue: usize,
        max_age: Duration,
        events: mpsc::UnboundedSender<JobEvent>,
    ) -> JobManager {
        JobManager {
            state: Arc::default(),
            events,
            store,
            search_path,
            shell_path: None,
            timeout,
            max_queue,
            max_age,
            kill_grace: Duration::from_secs(5),
        }
    }

    /// Also search the folders on the user's login shell `PATH`.
    pub fn with_shell_path(mut self) -> JobManager {
        self.shell_path = Some(Arc::default());
        self
    }

    /// The configured folders, then the login shell's. `refresh` asks the shell again, for an agent installed
    /// since the last look.
    pub async fn search_path(&self, refresh: bool) -> Vec<String> {
        let Some(cache) = &self.shell_path else {
            return self.search_path.clone();
        };
        let mut dirs = cache.lock().await;
        if refresh || dirs.is_none() {
            *dirs = Some(crate::shell_path::user_path().await);
        }
        crate::shell_path::merge(&self.search_path, dirs.as_deref().unwrap_or_default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn block(&self, reason: String) {
        self.lock().blocked = Some(reason);
    }

    pub fn blocked(&self) -> Option<String> {
        self.lock().blocked.clone()
    }

    pub fn max_queue(&self) -> usize {
        self.max_queue
    }

    /// Whether a submission to `lane` would be accepted right now, without enqueuing anything. The service loop is
    /// the only submitter, so capacity can only grow between this check and `submit`.
    pub fn admission(&self, lane: Lane) -> Submit {
        let s = self.lock();
        if s.closed || s.blocked.is_some() {
            Submit::Closed
        } else if s.queue.iter().filter(|j| j.lane == lane).count()
            >= lane.room().unwrap_or(self.max_queue)
        {
            Submit::QueueFull
        } else {
            Submit::Accepted
        }
    }

    pub fn submit(&self, id: String, prompt: String, spec: HarnessSpec) -> Submit {
        self.submit_to(Lane::Worker, None, id, prompt, spec)
    }

    pub fn submit_to(
        &self,
        lane: Lane,
        timeout: Option<Duration>,
        id: String,
        prompt: String,
        spec: HarnessSpec,
    ) -> Submit {
        match self.admission(lane) {
            Submit::Accepted => {}
            other => return other,
        }
        self.lock().queue.push_back(Job {
            id,
            prompt,
            spec,
            lane,
            timeout,
            queued_at: Instant::now(),
        });
        self.pump();
        Submit::Accepted
    }

    /// Cancels job `id` if it is running, or drops it from the queue; whether it was found. Either way it finishes
    /// as "cancelled".
    pub fn cancel(&self, id: &str) -> bool {
        let mut s = self.lock();
        if let Some(c) = s.cancels.get(id) {
            let _ = c.send(());
            return true;
        }
        let Some(i) = s.queue.iter().position(|j| j.id == id) else {
            return false;
        };
        let job = s.queue.remove(i).unwrap();
        self.dropped(job);
        true
    }

    /// A queued job that will never run ends like a cancelled one, so its record and reservation are released.
    fn dropped(&self, job: Job) {
        let _ = self.events.send(JobEvent::Finished {
            id: job.id,
            harness: job.spec.id,
            result: HarnessResult {
                success: false,
                exit_code: None,
                summary: "cancelled".into(),
            },
            clean: true,
        });
    }

    /// Running jobs, oldest first.
    pub fn running_jobs(&self) -> Vec<Running> {
        self.lock().started.clone()
    }

    /// Ids of jobs waiting to start in `lane`.
    pub fn queued(&self, lane: Lane) -> Vec<String> {
        self.lock()
            .queue
            .iter()
            .filter(|j| j.lane == lane)
            .map(|j| j.id.clone())
            .collect()
    }

    /// Rejects new work and cancels everything in flight.
    pub fn close(&self) {
        let mut s = self.lock();
        s.closed = true;
        for job in std::mem::take(&mut s.queue) {
            self.dropped(job);
        }
        for c in s.cancels.values() {
            let _ = c.send(());
        }
    }

    pub fn running(&self) -> usize {
        let s = self.lock();
        s.cancels.len() + s.queue.len()
    }

    /// Waits until nothing runs, up to `limit`.
    pub async fn drain(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.running() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Cancels any queued jobs whose external cancel marker (`zorad jobs cancel <id>`) has been written.
    pub fn cancel_marked_queued(&self) {
        let mut dropped = Vec::new();
        {
            let mut s = self.lock();
            let mut i = 0;
            while i < s.queue.len() {
                let id = &s.queue[i].id;
                let marked = cancel_marker(id).is_some_and(|m| os::cancel_requested(id, &m));
                if marked {
                    let job = s.queue.remove(i).unwrap();
                    remove_cancel_marker(&job.id);
                    dropped.push(job);
                } else {
                    i += 1;
                }
            }
        }
        for job in dropped {
            self.dropped(job);
        }
    }

    fn pump(&self) {
        let mut to_start = Vec::new();
        {
            let mut s = self.lock();
            if s.blocked.is_some() || s.closed {
                return;
            }
            let mut i = 0;
            while i < s.queue.len() {
                if s.queue[i].queued_at.elapsed() > self.max_age {
                    let job = s.queue.remove(i).unwrap();
                    let _ = self.events.send(JobEvent::Expired { id: job.id });
                    continue;
                }
                if cancel_marker(&s.queue[i].id)
                    .is_some_and(|m| os::cancel_requested(&s.queue[i].id, &m))
                {
                    let job = s.queue.remove(i).unwrap();
                    remove_cancel_marker(&job.id);
                    self.dropped(job);
                    continue;
                }
                if s.busy.contains(&s.queue[i].slot()) {
                    i += 1;
                    continue;
                }
                let job = s.queue.remove(i).unwrap();
                s.busy.insert(job.slot());
                let (tx, rx) = mpsc::unbounded_channel();
                s.cancels.insert(job.id.clone(), tx);
                s.started.push(Running {
                    id: job.id.clone(),
                    lane: job.lane,
                    since: Instant::now(),
                });
                to_start.push((job, rx));
            }
        }
        for (job, cancel) in to_start {
            let me = self.clone();
            tokio::spawn(async move {
                let (result, release) = me.run(&job, cancel).await;
                let _ = me.events.send(JobEvent::Finished {
                    id: job.id.clone(),
                    harness: job.spec.id.clone(),
                    result,
                    clean: release,
                });
                {
                    let mut s = me.lock();
                    s.cancels.remove(&job.id);
                    s.started.retain(|r| r.id != job.id);
                    if release {
                        s.busy.remove(&job.slot());
                    }
                }
                me.pump();
            });
        }
    }

    /// Returns the result and whether the workspace may be released (false when cleanup is unverified).
    async fn run(
        &self,
        job: &Job,
        mut cancel: mpsc::UnboundedReceiver<()>,
    ) -> (HarnessResult, bool) {
        let fail = |summary: String| HarnessResult {
            success: false,
            exit_code: None,
            summary,
        };
        let _ = self.events.send(JobEvent::Started {
            id: job.id.clone(),
            harness: job.spec.id.clone(),
        });
        if job.spec.dry_run {
            return (
                HarnessResult {
                    success: true,
                    exit_code: Some(0),
                    summary: format!("dry run: {}", job.prompt),
                },
                true,
            );
        }
        let mut search_path = self.search_path(false).await;
        let mut resolved = resolve_command(&job.spec.executable, &search_path);
        if resolved.is_err() && self.shell_path.is_some() {
            search_path = self.search_path(true).await;
            resolved = resolve_command(&job.spec.executable, &search_path);
        }
        let mut argv = match resolved {
            Ok(argv) => argv,
            Err(e) => return (fail(e), true),
        };
        let mut env: Vec<(String, String)> =
            std::env::vars().filter(|(k, _)| k != "PATH").collect();
        env.push(("PATH".into(), search_path.join(PATH_SEPARATOR)));
        env.extend(job.spec.env.iter().cloned());
        argv.extend(job.spec.argv(&job.prompt));
        let spec = JobSpec {
            argv,
            cwd: job.spec.workspace.clone(),
            env,
            capture_limit: 64 * 1024,
            kill_grace_ms: self.kill_grace.as_millis() as u64,
            name: job.id.clone(),
            cancel_marker: cancel_marker(&job.id)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            trace_path: trace_file(&job.id)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            stderr_trace_path: stderr_trace_file(&job.id)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };

        let exe_self = std::env::current_exe().unwrap_or_else(|_| "zorad".into());
        let mut guard = Command::new(exe_self);
        guard
            .arg("__guard")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        os::detach(&mut guard);
        let mut child = match guard.spawn() {
            Ok(c) => c,
            Err(e) => return (fail(format!("cannot start job guard: {e}")), true),
        };
        let mut stdin = child.stdin.take();
        let mut lines = FramedRead::new(
            child.stdout.take().unwrap(),
            LinesCodec::new_with_max_length(512 * 1024),
        );
        send_guard(&mut stdin, CoreMsg::Spec(spec)).await;

        let timeout = job.timeout.unwrap_or(self.timeout);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut registration: Option<(i32, i64)> = None;
        let mut exited: Option<GuardMsg> = None;
        let mut cleaned: Option<bool> = None;
        let mut failed: Option<String> = None;
        let mut timed_out = false;
        let mut cancel_sent = false;
        // A cancel was asked for (by voice, the core, or `zorad jobs cancel`), apart from timeouts and shutdown.
        let mut cancel_asked = false;
        // Once the guard has been told to stop (Cancel or EOF), it gets a bounded time to report `cleaned`.
        let stop_limit = self.kill_grace + Duration::from_secs(10);
        let mut give_up: Option<tokio::time::Instant> = None;
        // `zorad jobs cancel` is observed here too, so a guard that never reacts still gets the bounded deadline.
        let marker = cancel_marker(&job.id).unwrap_or_default();
        let mut request_check = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                line = lines.next() => {
                    // EOF or a framing error: stop reading; cleanup below is bounded either way.
                    let Some(Ok(line)) = line else { break };
                    match serde_json::from_str::<GuardMsg>(&line) {
                        Ok(GuardMsg::Registered { guard_pid, guard_start, pgid, gate_start }) => {
                            let (id, boot) = (job.id.clone(), os::boot_id());
                            let stored = self
                                .store
                                .call(move |s| s.set_job_owner(&id, &boot, guard_pid as i64, guard_start, pgid as i64, gate_start))
                                .await;
                            pause_after_owner_for_tests().await;
                            // Shutdown, cancellation or the deadline may have arrived during the durable write. A
                            // cancel taken here is recorded before the guard is told, so the outcome says so.
                            if cancel.try_recv().is_ok() {
                                cancel_asked = true;
                            }
                            let cancelled = cancel_asked || self.lock().closed || tokio::time::Instant::now() >= deadline;
                            if cancelled {
                                // The gate never gets "go": EOF makes the guard kill it, and nothing executes.
                                registration = Some((pgid, gate_start));
                                cancel_sent = true;
                                stdin = None;
                                give_up = Some(tokio::time::Instant::now() + stop_limit);
                            } else if matches!(stored, Some(Ok(()))) {
                                registration = Some((pgid, gate_start));
                                let id = job.id.clone();
                                self.store.send_critical(move |s| s.set_status(&id, "running"));
                                send_guard(&mut stdin, CoreMsg::Go).await;
                            } else {
                                // Without durable ownership nothing may execute: EOF makes the guard kill the gate.
                                stdin = None;
                                give_up = Some(tokio::time::Instant::now() + stop_limit);
                            }
                        }
                        Ok(m @ GuardMsg::Exited { .. }) => exited = Some(m),
                        Ok(GuardMsg::Cleaned { ok }) => { cleaned = Some(ok); break; }
                        Ok(GuardMsg::Failed { error }) => failed = Some(error),
                        Ok(GuardMsg::Cancelling) => {
                            cancel_asked = true;
                            cancel_sent = true;
                            give_up.get_or_insert(tokio::time::Instant::now() + stop_limit);
                        }
                        Err(_) => {}
                    }
                }
                _ = tokio::time::sleep_until(deadline), if !cancel_sent => {
                    timed_out = true;
                    cancel_sent = true;
                    give_up = Some(tokio::time::Instant::now() + stop_limit);
                    send_guard(&mut stdin, CoreMsg::Cancel).await;
                }
                Some(()) = cancel.recv(), if !cancel_sent => {
                    cancel_asked = true;
                    cancel_sent = true;
                    give_up = Some(tokio::time::Instant::now() + stop_limit);
                    send_guard(&mut stdin, CoreMsg::Cancel).await;
                }
                // A guard that never reports is handled below: killed, and its job cleaned only with verified identity.
                _ = tokio::time::sleep_until(give_up.unwrap_or(deadline)), if give_up.is_some() => break,
                _ = request_check.tick(), if !cancel_sent && registration.is_some() => {
                    if os::cancel_requested(&job.id, &marker) {
                        cancel_asked = true;
                        cancel_sent = true;
                        give_up = Some(tokio::time::Instant::now() + stop_limit);
                        send_guard(&mut stdin, CoreMsg::Cancel).await;
                    }
                }
            }
        }
        // Close both pipes first: a guard blocked writing an oversized frame must not hang us. Then wait for it
        // with a bound, escalating to its own group.
        drop(stdin);
        drop(lines);
        let guard_pid = child.id().map(|p| p as i32);
        if tokio::time::timeout(self.kill_grace + Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            if let Some(gp) = guard_pid {
                os::kill_detached(gp);
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), child.kill()).await;
        }

        let cleanup_ok = match (cleaned, registration) {
            (Some(ok), _) => ok,
            (None, None) => true, // never registered, so nothing ran
            (None, Some((pgid, gate_start))) => {
                // The guard died without reporting; clean up only with verified identity.
                let id = job.id.clone();
                tokio::task::spawn_blocking(move || {
                    os::reap_job(&id, pgid, gate_start, Duration::from_secs(5))
                })
                .await
                .unwrap_or(false)
            }
        };
        if !cleanup_ok {
            let reason = format!(
                "job process group {} may still be running; check it, then run `zorad jobs clear {}`",
                registration.map(|r| r.0).unwrap_or(0),
                job.id
            );
            let id = job.id.clone();
            self.store
                .send_critical(move |s| s.set_status(&id, "ambiguous"));
            self.block(reason.clone());
            let _ = self.events.send(JobEvent::AdmissionClosed { reason });
        }

        if cleanup_ok {
            remove_cancel_marker(&job.id);
        }
        let result = match exited {
            _ if failed.is_some() => fail(failed.unwrap_or_default()),
            _ if timed_out => fail(format!("timed out after {}s", timeout.as_secs())),
            Some(GuardMsg::Exited {
                cancelled: true, ..
            }) => fail("cancelled".into()),
            Some(GuardMsg::Exited {
                code: Some(code),
                stdout,
                stderr,
                ..
            }) => job.spec.summarize(code, &stdout, &stderr),
            Some(GuardMsg::Exited {
                signal: Some(sig), ..
            }) => fail(format!("killed by signal {sig}")),
            // The guard never reported, but the cancel it was given is done and verified.
            _ if cancel_asked && cleanup_ok => fail("cancelled".into()),
            _ => fail("job guard ended unexpectedly".into()),
        };
        (result, cleanup_ok)
    }
}

/// Tests only: widens the window between the durable ownership write and Go.
async fn pause_after_owner_for_tests() {
    if let Some(ms) = std::env::var("ZORA_TEST_PAUSE_AFTER_OWNER_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

fn cancel_dir() -> std::path::PathBuf {
    crate::service::database_path().with_file_name("cancel")
}

/// Private folder holding per-job live stdout/stderr trace logs (`<id>.log`).
pub fn traces_dir() -> std::path::PathBuf {
    crate::service::database_path().with_file_name("traces")
}

/// Private folder holding advisory session locks while an interactive Trace session is open.
pub fn sessions_dir() -> std::path::PathBuf {
    crate::service::database_path().with_file_name("sessions")
}

/// Path to the live stdout/stderr trace log for job `id`.
pub fn trace_file(id: &str) -> Option<std::path::PathBuf> {
    marker_name(id).then(|| traces_dir().join(format!("{id}.log")))
}

/// Path to the stderr-only live trace log for job `id` (created lazily when stderr is written).
pub fn stderr_trace_file(id: &str) -> Option<std::path::PathBuf> {
    marker_name(id).then(|| traces_dir().join(format!("{id}.err.log")))
}

/// Removes trace log files owned by Zora whose job id is no longer retained in the `commands` table.
pub fn prune_traces(live_ids: &HashSet<String>) {
    os::prune_trace_logs(&traces_dir(), live_ids);
}

/// The file `zorad jobs cancel` creates to ask a Unix guard to cancel job `id` (Windows uses a named event).
pub fn cancel_marker(id: &str) -> Option<std::path::PathBuf> {
    marker_name(id).then(|| cancel_dir().join(id))
}

/// Whether `id` can name a cancel marker: letters, digits, `-` and `_` only.
pub fn marker_name(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn remove_cancel_marker(id: &str) {
    if let Some(p) = cancel_marker(id) {
        let _ = std::fs::remove_file(p);
    }
}

async fn send_guard(stdin: &mut Option<ChildStdin>, msg: CoreMsg) {
    let line = serde_json::to_string(&msg).unwrap_or_default() + "\n";
    if let Some(s) = stdin.as_mut() {
        let _ = s.write_all(line.as_bytes()).await;
        let _ = s.flush().await;
    }
}

/// Startup recovery for jobs a previous core left behind. Err means admission must stay closed.
pub async fn recover(store: &StoreHandle) -> Result<usize, String> {
    let jobs = store
        .call(|s| s.non_final_jobs())
        .await
        .ok_or("store unavailable")??;
    os::prune_cancel_markers(&cancel_dir(), &jobs.iter().map(|j| j.id.clone()).collect());
    let mut recovered = 0;
    for job in jobs {
        let id = job.id.clone();
        let mark = |status: &'static str| {
            if status == "interrupted" {
                remove_cancel_marker(&id);
            }
            let id = id.clone();
            store.send_critical(move |s| s.set_status(&id, status));
        };
        match os::owner(job.boot_id.as_deref()) {
            // A different boot means none of the recorded processes can still exist: no signals, no manual check.
            os::Owner::OtherBoot => {
                mark("interrupted");
                recovered += 1;
                continue;
            }
            // Not visible from here, so not provably gone: admission stays closed.
            os::Owner::Elsewhere(why) => {
                return Err(format!(
                    "job {id} {why}; check it, then run `zorad jobs clear {id}`"
                ));
            }
            os::Owner::Here => {}
        }
        if job.status == "ambiguous" {
            return Err(format!(
                "job {} needs a manual check (process group {:?}); then run `zorad jobs clear {}`",
                id, job.job_pgid, id
            ));
        }
        // A live guard of ours is already cleaning up (it saw liveness EOF): give it time.
        if let (Some(gpid), Some(gstart)) = (job.guard_pid, job.guard_start) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while os::start_time(gpid as i32) == Some(gstart) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let ok = match (job.job_pgid, job.gate_start) {
            (None, _) => true,
            (Some(pgid), Some(gate_start)) => {
                let id = id.clone();
                tokio::task::spawn_blocking(move || {
                    os::reap_job(&id, pgid as i32, gate_start, Duration::from_secs(5))
                })
                .await
                .unwrap_or(false)
            }
            (Some(pgid), None) => os::job_gone(&id, pgid as i32),
        };
        if ok {
            mark("interrupted");
            recovered += 1;
        } else {
            mark("ambiguous");
            return Err(format!(
                "job {} left process group {:?} that cannot be verified as Zora's; check it, then run `zorad jobs clear {}`",
                id, job.job_pgid, id
            ));
        }
    }
    Ok(recovered)
}

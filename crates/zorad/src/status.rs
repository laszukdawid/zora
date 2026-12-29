//! Questions about the jobs, answered without a model: "how's it going?", "status", "stop Claude". For a Pi job
//! the answer can include its last step, read from the tail of its session file and said as a fixed phrase: never
//! the command's arguments or output, which can hold anything.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zora_core::detector::tokens;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Status,
    /// Stop the jobs of this harness, or every job.
    Stop(Option<String>),
}

/// Words around a question that don't change it.
const SOFT: [&str; 12] = [
    "so", "ok", "okay", "hey", "please", "now", "zora", "the", "my", "then", "and", "uh",
];

/// "How's it going?", "status", "what are you working on?", "stop Claude", "stop everything".
/// `harness_for` maps a spoken agent name to its harness.
pub fn control(text: &str, harness_for: impl Fn(&str) -> Option<String>) -> Option<Control> {
    let all = tokens(text);
    let t: Vec<&str> = all
        .iter()
        .map(String::as_str)
        .filter(|w| !SOFT.contains(w))
        .collect();
    let s = t.join(" ");
    if t.len() <= 8 && is_status(&t, &s) {
        return Some(Control::Status);
    }
    if let [verb, rest @ ..] = t.as_slice()
        && matches!(*verb, "stop" | "cancel" | "kill")
        && !rest.is_empty()
        && rest.len() <= 3
    {
        let rest: Vec<&str> = rest
            .iter()
            .copied()
            .filter(|w| !matches!(*w, "job" | "jobs" | "agent" | "task" | "work"))
            .collect();
        return match rest.as_slice() {
            ["everything"] | ["all"] | ["all", "of", "it"] | ["them", "all"] => {
                Some(Control::Stop(None))
            }
            [name] => harness_for(name).map(|h| Control::Stop(Some(h))),
            _ => None,
        };
    }
    None
}

fn is_status(t: &[&str], s: &str) -> bool {
    // After the soft words ("the", "my") are gone.
    const EXACT: [&str; 16] = [
        "status",
        "whats status",
        "what is status",
        "status update",
        "any update",
        "job status",
        "jobs",
        "whats running",
        "what is running",
        "anything running",
        "is anything running",
        "what are you doing",
        "what are you working on",
        "are you done",
        "is it done",
        "are we done",
    ];
    if EXACT.contains(&s) {
        return true;
    }
    // "how's it going", "how is the review going", "how's Claude doing", "how far along is it".
    let how = matches!(t.first(), Some(&"hows") | Some(&"how"));
    let tail = matches!(
        t.last(),
        Some(&"going") | Some(&"doing") | Some(&"coming") | Some(&"along")
    );
    how && tail && t.len() <= 6
}

/// A worker that is running, as the status answer tells it.
pub struct Job {
    /// "Claude", or "the agent".
    pub agent: String,
    pub asked: String,
    pub running_for: Duration,
    /// The agent's session and workspace, for its last step.
    pub session: Option<(String, String)>,
    pub started: SystemTime,
}

/// The spoken status: who is on what, for how long, and the last step when it can be read.
pub fn describe(running: &[Job], waiting: usize, last: Option<(&str, Duration)>) -> String {
    let mut parts = Vec::new();
    for j in running {
        let mut p = format!(
            "{} has been on \"{}\" for {}",
            capitalize(&j.agent),
            words(&j.asked, 8),
            spoken_duration(j.running_for)
        );
        match j
            .session
            .as_ref()
            .and_then(|(s, ws)| last_step(s, ws, j.started))
        {
            Some(step) => p += &format!("; last step: {step}"),
            None => p += "; no update yet",
        }
        parts.push(p + ".");
    }
    if running.is_empty() {
        parts.push("Nothing is running.".into());
        if let Some((asked, ago)) = last {
            parts.push(format!(
                "The last job, \"{}\", finished {} ago.",
                words(asked, 8),
                spoken_duration(ago)
            ));
        }
    }
    match waiting {
        0 => {}
        1 => parts.push("One more is waiting.".into()),
        n => parts.push(format!("{n} more are waiting.")),
    }
    parts.join(" ")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// The first `n` words, "…" when cut.
fn words(s: &str, n: usize) -> String {
    let w: Vec<&str> = s.split_whitespace().collect();
    if w.len() <= n {
        w.join(" ")
    } else {
        format!("{}…", w[..n].join(" "))
    }
}

pub fn spoken_duration(d: Duration) -> String {
    match d.as_secs() {
        0..=1 => "a moment".into(),
        s @ 2..=89 => format!("{s} seconds"),
        s @ 90..=5399 => match s / 60 {
            1 => "a minute".into(),
            m => format!("{m} minutes"),
        },
        s => match s / 3600 {
            1 => "an hour".into(),
            h => format!("{h} hours"),
        },
    }
}

/// Pi's session for `session` (`~/.pi/agent/sessions/<cwd>/<time>_<session>.jsonl`), or under an
/// explicit `session_dir` / `agent_dir` configured on the harness.
/// Pi keeps a workspace's sessions in one folder named after its path: `/Users/me/ws` → `--Users-me-ws--`.
pub fn pi_session(session: &str, workspace: &str) -> Option<PathBuf> {
    pi_session_in(session, workspace, None, None)
}

/// Strips Windows verbatim path prefixes (`\\?\UNC\`, `\\?\`) so path encoding matches external tools.
pub fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// Pi's per-workspace session folder name:
/// - Unix: `/Users/me/ws` → `--Users-me-ws--`
/// - Windows: `C:\work\repo` (or `\\?\C:\work\repo`) → `--C--work-repo--`
pub fn pi_workspace_folder(workspace: &str) -> Option<String> {
    if workspace.trim().is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(workspace)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| workspace.to_string());
    let cleaned = strip_verbatim_prefix(&resolved);
    let trimmed = cleaned.trim_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let encoded: String = trimmed
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            _ => c,
        })
        .collect();
    Some(format!("--{encoded}--"))
}

/// Resolves a Pi session file honoring optional `--session-dir` / `PI_CODING_AGENT_SESSION_DIR` and
/// `--agent-dir` / `PI_CODING_AGENT_DIR` overrides.
pub fn pi_session_in(
    session: &str,
    workspace: &str,
    session_dir: Option<&Path>,
    agent_dir: Option<&Path>,
) -> Option<PathBuf> {
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let folder = pi_workspace_folder(workspace);
    let mut dirs = Vec::new();
    if let Some(sd) = session_dir {
        dirs.push(sd.to_path_buf());
        if let Some(ref f) = folder {
            dirs.push(sd.join(f));
        }
    } else if let Some(ad) = agent_dir {
        if let Some(ref f) = folder {
            dirs.push(ad.join("sessions").join(f));
        }
        dirs.push(ad.join("sessions"));
    } else if let (Some(home), Some(f)) = (zora_core::config::home_dir(), folder) {
        dirs.push(home.join(".pi/agent/sessions").join(f));
    }
    let suffix = format!("_{session}.jsonl");
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        if let Some(found) = entries.flatten().take(10_000).map(|e| e.path()).find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix))
                && std::fs::metadata(p).is_ok_and(|m| m.is_file())
        }) {
            return Some(found);
        }
    }
    None
}

/// The last step of Pi session `session`, run in `workspace`, taken since `since`, as a fixed phrase.
pub fn last_step(session: &str, workspace: &str, since: SystemTime) -> Option<String> {
    last_step_in(&pi_session(session, workspace)?, since)
}

/// Off-loop progress probe for a running job: reuses `cached_path` when present, otherwise resolves the Pi
/// session file once, and reads the latest allowlisted step since `since`. Returns `(resolved_path, step)`.
pub fn probe_step(
    session: &str,
    workspace: &str,
    cached_path: Option<PathBuf>,
    since: SystemTime,
) -> (Option<PathBuf>, Option<String>) {
    let path = cached_path.or_else(|| pi_session(session, workspace));
    let step = path.as_deref().and_then(|p| last_step_in(p, since));
    (path, step)
}

/// How much of the end of a session file is read.
const TAIL_BYTES: u64 = 256 * 1024;

pub fn last_step_in(path: &Path, since: SystemTime) -> Option<String> {
    // Only a regular file: opening a pipe would block.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let from = len.saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::new();
    f.take(TAIL_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.split('\n').collect();
    // The last piece has no newline yet: a line still being written. The first may be cut by the seek.
    lines.pop();
    if from > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let since = since.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64;
    for line in lines.iter().rev() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["type"] != "message" || v["message"]["role"] != "assistant" {
            continue;
        }
        let at = v["timestamp"].as_str().and_then(iso_millis)?;
        if at < since {
            // Older than the job: a resumed session with no new step yet.
            return None;
        }
        let calls = v["message"]["content"].as_array()?;
        if let Some(call) = calls.iter().rev().find(|c| c["type"] == "toolCall") {
            return step(
                call["name"].as_str().unwrap_or_default(),
                &call["arguments"],
            );
        }
    }
    None
}

/// "2026-12-06T23:47:45.493Z" → milliseconds since the epoch.
pub fn iso_millis(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[10] != b'T' || !s.ends_with('Z') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let ms = match s.get(19..20) {
        Some(".") => num(20..23).unwrap_or(0),
        _ => 0,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + ms)
}

/// A fixed phrase for a tool call. Only a PR number (digits) is taken from the arguments.
fn step(tool: &str, args: &serde_json::Value) -> Option<String> {
    let fixed = |s: &str| Some(s.to_string());
    match tool {
        "read" => fixed("read a file"),
        "edit" => fixed("edited a file"),
        "write" => fixed("wrote a file"),
        "grep" | "find" | "ls" => fixed("searched the files"),
        "bash" => shell_step(args["command"].as_str().unwrap_or_default()),
        t if t.starts_with("mcp__") => {
            let t = t.to_ascii_lowercase();
            let app = [
                "slack", "notion", "github", "jira", "linear", "gmail", "calendar",
            ]
            .into_iter()
            .find(|a| t.contains(a));
            Some(match app {
                Some(a) => format!("used {}", capitalize(a)),
                None => "used a connected app".into(),
            })
        }
        _ => None,
    }
}

fn shell_step(cmd: &str) -> Option<String> {
    let w: Vec<&str> = cmd.split_whitespace().collect();
    let has = |seq: &[&str]| w.windows(seq.len()).position(|x| x == seq);
    let pr = |at: usize| {
        w.get(at)
            .map(|n| n.trim_end_matches([';', ',', '&', '|', ')']))
            .filter(|n| !n.is_empty() && n.len() <= 6 && n.chars().all(|c| c.is_ascii_digit()))
            .map(|n| format!(" {n}"))
            .unwrap_or_default()
    };
    if let Some(i) = has(&["gh", "pr"]) {
        let n = pr(i + 3);
        let pr_name = if n.is_empty() {
            "a pull request".to_string()
        } else {
            format!("PR{n}")
        };
        return Some(match w.get(i + 2).copied() {
            Some("view") => format!("requested details for {pr_name}"),
            Some("diff") => format!("read the changes in {pr_name}"),
            Some("checks") => format!("checked the checks on {pr_name}"),
            Some("list") => "listed pull requests".into(),
            Some("merge") => format!("asked to merge {pr_name}"),
            Some("review") => format!("worked on a review of {pr_name}"),
            Some("comment") => format!("commented on {pr_name}"),
            Some("create") => "opened a pull request".into(),
            _ => "worked with pull requests".into(),
        });
    }
    if has(&["gh", "issue"]).is_some() {
        return Some("looked at an issue".into());
    }
    if has(&["gh"]).is_some() {
        return Some("queried GitHub".into());
    }
    let first = w.first().map(|p| p.rsplit('/').next().unwrap_or(p));
    let sub = w.get(1).copied();
    Some(
        match (first, sub) {
            (Some("git"), Some("commit")) => "made a commit",
            (Some("git"), Some("push")) => "pushed changes",
            (Some("git"), _) => "looked at the Git history",
            (Some("cargo" | "npm" | "pnpm" | "go"), Some("test")) | (Some("pytest"), _) => {
                "ran the tests"
            }
            (Some("cargo" | "make" | "go"), Some("build")) => "built the project",
            (Some("curl" | "wget"), _) => "made a web request",
            (Some("zorad"), Some("screenshot")) => "took a screenshot",
            (Some("zorad"), Some("record")) => "worked with a screen recording",
            (Some("app"), _) => "switched apps",
            (
                Some("rg" | "grep" | "find" | "ls" | "cat" | "head" | "tail" | "jq" | "sed" | "wc"),
                _,
            ) => "looked through files",
            _ => "ran a shell command",
        }
        .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn names(w: &str) -> Option<String> {
        matches!(w, "claude" | "pi").then(|| w.to_string())
    }

    #[test]
    fn status_and_stop_are_recognized_and_other_talk_is_not() {
        for s in [
            "status",
            "How's it going?",
            "how is the review going",
            "What's the status?",
            "what are you working on",
            "Zora, how's Claude doing?",
        ] {
            assert_eq!(control(s, names), Some(Control::Status), "{s}");
        }
        assert_eq!(
            control("Stop Claude.", names),
            Some(Control::Stop(Some("claude".into())))
        );
        assert_eq!(
            control("cancel the pi job", names),
            Some(Control::Stop(Some("pi".into())))
        );
        assert_eq!(control("stop everything", names), Some(Control::Stop(None)));
        for s in [
            "show me Firefox",
            "how do I fix the build going forward with the new compiler",
            "stop the music",
            "what's the status of PR 74 on GitHub and what did Anna say",
        ] {
            assert_eq!(control(s, names), None, "{s}");
        }
    }

    fn session(lines: &[String], partial: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("zora-pi-{}.jsonl", uuid::Uuid::new_v4()));
        let mut f = std::fs::File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        write!(f, "{partial}").unwrap();
        p
    }

    fn call(at: &str, name: &str, args: serde_json::Value) -> String {
        serde_json::json!({"type": "message", "timestamp": at, "message": {"role": "assistant",
            "content": [{"type": "toolCall", "name": name, "arguments": args}]}})
        .to_string()
    }

    fn at(iso: &str) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(iso_millis(iso).unwrap() as u64)
    }

    #[test]
    fn the_last_step_is_a_fixed_phrase_and_never_the_arguments() {
        let p = session(
            &[
                call(
                    "2026-12-06T10:00:01.000Z",
                    "read",
                    serde_json::json!({"path": "/x"}),
                ),
                call(
                    "2026-12-06T10:00:02.000Z",
                    "bash",
                    serde_json::json!({"command": "GH_TOKEN=ghp_secret123 gh pr view 74 --json title"}),
                ),
            ],
            "{\"type\":\"message\",\"timest",
        );
        let step = last_step_in(&p, at("2026-12-06T10:00:00.000Z")).unwrap();
        assert_eq!(step, "requested details for PR 74");
        assert!(!step.contains("secret"));
    }

    #[test]
    fn a_resumed_session_with_no_new_step_says_nothing() {
        let p = session(
            &[call(
                "2026-12-06T09:00:00.000Z",
                "read",
                serde_json::json!({}),
            )],
            "",
        );
        assert_eq!(last_step_in(&p, at("2026-12-06T10:00:00.000Z")), None);
    }

    #[test]
    fn unknown_shell_commands_get_a_generic_phrase() {
        assert_eq!(
            shell_step("python3 -c 'print(open(\"/etc/passwd\").read())'").as_deref(),
            Some("ran a shell command")
        );
        assert_eq!(
            shell_step("gh pr merge 12; echo $SECRET").as_deref(),
            Some("asked to merge PR 12")
        );
    }

    #[test]
    fn iso_timestamps_parse() {
        assert_eq!(iso_millis("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(
            iso_millis("2000-03-01T00:00:00.000Z"),
            Some(951_868_800_000)
        );
    }

    #[test]
    fn status_reads_like_speech() {
        let s = describe(
            &[],
            0,
            Some(("review PR 74 and tell me", Duration::from_secs(150))),
        );
        assert_eq!(
            s,
            "Nothing is running. The last job, \"review PR 74 and tell me\", finished 2 minutes ago."
        );
    }
}

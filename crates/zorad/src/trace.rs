//! Live and post-run trace viewer for Zora jobs (`zorad jobs trace <id>`).
//!
//! - For a finished Pi or Claude job in an interactive terminal whose session file exists on disk, opens the
//!   agent's own interactive TUI directly on that session (`pi --session <path>` or `claude --resume <id>` in its
//!   workspace) so the user can inspect the full workflow and optionally continue it.
//! - For an active job (`queued`, `starting`, `running`) — or when `--no-open` / non-TTY / another harness is
//!   used — streams the agent's trace live (Pi/Claude session JSONL when available, plus the guard's per-job
//!   stdout/stderr log) and optionally hands over to the interactive agent TUI once finished.

use crate::{jobs, os, service, shell_path, status};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zora_core::config::{Config, Harness, PATH_SEPARATOR, expand_tilde, home_dir};
use zora_core::harness::{HarnessSpec, resolve_command};
use zora_core::store::{CommandRow, Store};

const MAX_TOOL_RESULT_LINES: usize = 30;
const MAX_TOOL_RESULT_CHARS: usize = 2400;
const MAX_TOOL_ARGS_CHARS: usize = 500;
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const TRUNCATION_MARKER: &str = "[zora: trace truncated at 2 MiB]";

/// Non-secret execution metadata persisted with each worker job so `zorad jobs trace`
/// can find the original session storage and replay the exact tool/permission restrictions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct TraceMeta {
    pub kind: String,
    pub executable: String,
    pub read_only: bool,
    /// True only when every CLI argument from the job was either a known non-interactive flag
    /// or an allowlisted secret-free flag preserved in `replay_args`. When false, interactive
    /// handoff is declined so unknown restrictions are never dropped and inline secrets are
    /// never persisted to SQLite.
    pub replay_safe: bool,
    /// Allowlisted non-secret restriction/model flags captured from the job's argv.
    pub replay_args: Vec<String>,
    pub pi_session_dir: Option<String>,
    pub pi_agent_dir: Option<String>,
    pub claude_config_dir: Option<String>,
}

/// Captures non-secret storage paths and allowlisted restriction flags from a submitted worker `HarnessSpec`.
pub fn serialize_job_meta(spec: &HarnessSpec, workspace: &str, read_only: bool) -> String {
    let ws = (!workspace.trim().is_empty()).then_some(workspace);
    let env_get = |k: &str| {
        spec.env
            .iter()
            .rev()
            .find(|(ek, _)| ek == k)
            .map(|(_, v)| v.clone())
    };
    let pi_agent_dir = extract_flag_value(&spec.args, "--agent-dir")
        .and_then(|v| resolve_dir_value(&v, ws))
        .or_else(|| {
            env_get("PI_CODING_AGENT_DIR")
                .or_else(|| std::env::var("PI_CODING_AGENT_DIR").ok())
                .and_then(|v| resolve_dir_value(&v, ws))
        });
    let pi_session_dir = extract_flag_value(&spec.args, "--session-dir")
        .and_then(|v| resolve_dir_value(&v, ws))
        .or_else(|| {
            env_get("PI_CODING_AGENT_SESSION_DIR")
                .or_else(|| std::env::var("PI_CODING_AGENT_SESSION_DIR").ok())
                .and_then(|v| resolve_dir_value(&v, ws))
        })
        .or_else(|| read_pi_settings_session_dir(ws, pi_agent_dir.as_deref()));
    let claude_config_dir = env_get("CLAUDE_CONFIG_DIR")
        .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
        .and_then(|v| resolve_dir_value(&v, ws));

    let (replay_args, replay_safe) = extract_replay_args(&spec.kind, &spec.args);
    let meta = TraceMeta {
        kind: spec.kind.clone(),
        executable: spec.executable.clone(),
        read_only,
        replay_safe,
        replay_args,
        pi_session_dir: pi_session_dir.map(|p| p.to_string_lossy().into_owned()),
        pi_agent_dir: pi_agent_dir.map(|p| p.to_string_lossy().into_owned()),
        claude_config_dir: claude_config_dir.map(|p| p.to_string_lossy().into_owned()),
    };
    serde_json::to_string(&meta).unwrap_or_default()
}

/// Allowlists interactive-safe, secret-free flags from a job's `args`:
/// - Strips known non-interactive, per-turn, session, and system-prompt flags.
/// - Preserves only explicitly allowlisted restriction/model/storage flags.
/// - Rejects any unrecognized or secret-bearing flag (such as `--settings`, `--mcp-config`,
///   `--api-key`), returning `(Vec::new(), false)` so secrets are never written to SQLite and
///   interactive launch falls back cleanly to the read-only trace viewer.
fn extract_replay_args(kind: &str, args: &[String]) -> (Vec<String>, bool) {
    if !matches!(kind, "pi" | "claude") {
        return (Vec::new(), false);
    }
    const DROP_WITH_VALUE: [&str; 8] = [
        "--session-id",
        "--resume",
        "--session",
        "--output-format",
        "--append-system-prompt",
        "--system-prompt",
        "--mode",
        "-r",
    ];
    const DROP_FLAG: [&str; 4] = ["-p", "--print", "-c", "--continue"];

    const PI_BARE: [&str; 9] = [
        "--no-mcp",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--offline",
        "--no-session",
        "--verbose",
    ];
    const PI_VALUE: [&str; 6] = [
        "--tools",
        "--model",
        "--provider",
        "--thinking",
        "--session-dir",
        "--agent-dir",
    ];

    const CLAUDE_BARE: [&str; 2] = ["--strict-mcp-config", "--verbose"];
    const CLAUDE_VALUE: [&str; 8] = [
        "--permission-mode",
        "--model",
        "--fallback-model",
        "--effort",
        "--max-turns",
        "--add-dir",
        "--agent",
        "--betas",
    ];
    const CLAUDE_VARIADIC: [&str; 5] = [
        "--allowedTools",
        "--allowed-tools",
        "--disallowedTools",
        "--disallowed-tools",
        "--tools",
    ];

    let (allow_bare, allow_value, allow_variadic): (&[&str], &[&str], &[&str]) = match kind {
        "pi" => (&PI_BARE, &PI_VALUE, &[]),
        "claude" => (&CLAUDE_BARE, &CLAUDE_VALUE, &CLAUDE_VARIADIC),
        _ => return (Vec::new(), false),
    };

    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "{prompt}" || DROP_FLAG.contains(&a.as_str()) {
            i += 1;
            continue;
        }
        if DROP_WITH_VALUE.contains(&a.as_str()) {
            i = (i + 2).min(args.len());
            continue;
        }
        if let Some((flag, _)) = a.split_once('=') {
            if DROP_WITH_VALUE.contains(&flag) {
                i += 1;
                continue;
            }
            if allow_value.contains(&flag) || allow_variadic.contains(&flag) {
                out.push(a.clone());
                i += 1;
                continue;
            }
            return (Vec::new(), false);
        }
        if allow_bare.contains(&a.as_str()) {
            out.push(a.clone());
            i += 1;
            continue;
        }
        if allow_value.contains(&a.as_str()) {
            let Some(val) = args.get(i + 1) else {
                return (Vec::new(), false);
            };
            out.push(a.clone());
            out.push(val.clone());
            i += 2;
            continue;
        }
        if allow_variadic.contains(&a.as_str()) {
            out.push(a.clone());
            i += 1;
            let mut count = 0;
            while i < args.len() && !args[i].starts_with('-') && args[i] != "{prompt}" {
                out.push(args[i].clone());
                i += 1;
                count += 1;
            }
            if count == 0 {
                return (Vec::new(), false);
            }
            continue;
        }
        // Any unknown or potentially secret-bearing flag (e.g. `--settings`, `--mcp-config`, `--api-key`)
        // is refused so it is never copied into SQLite and unknown restrictions are never dropped.
        return (Vec::new(), false);
    }
    (out, true)
}

pub fn run(config_path: Option<PathBuf>, rest: &[String]) -> i32 {
    let mut id: Option<&str> = None;
    let mut no_open = false;
    let mut wait = false;
    let mut follow = false;

    for arg in rest {
        match arg.as_str() {
            "--no-open" => no_open = true,
            "--wait" => wait = true,
            "--follow" | "-f" => follow = true,
            "-h" | "--help" => {
                println!(
                    "usage: zorad jobs trace <id> [--follow] [--no-open] [--wait]\n\n\
                     Show live or completed traces for a job. For finished Pi or Claude jobs in a\n\
                     terminal, opens the agent's interactive session unless --no-open is passed."
                );
                return 0;
            }
            a if a.starts_with('-') => {
                eprintln!("zorad jobs trace: unknown option {a}");
                return 2;
            }
            a if id.is_none() => id = Some(a),
            a => {
                eprintln!("zorad jobs trace: unexpected argument {a}");
                return 2;
            }
        }
    }

    let Some(id_prefix) = id else {
        eprintln!("usage: zorad jobs trace <id> [--follow] [--no-open] [--wait]");
        return 2;
    };

    let db = service::database_path();
    let row = match Store::open(&db, true).and_then(|s| s.command_by_prefix(id_prefix)) {
        Ok(Some(r)) => r,
        Ok(None) => {
            eprintln!("zorad: no job matching {id_prefix}");
            if wait && is_interactive_tty() {
                wait_for_close();
            }
            return 1;
        }
        Err(e) => {
            eprintln!("zorad: {e}");
            if wait && is_interactive_tty() {
                wait_for_close();
            }
            return if e.starts_with("ambiguous job id") {
                2
            } else {
                1
            };
        }
    };

    let config = load_config_best_effort(config_path);
    let info = resolve_job_context(&row, &config);
    let tty = is_interactive_tty();
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();

    if tty {
        let short: String = sanitize_title(&row.id).chars().take(8).collect();
        let harness = sanitize_title(&row.harness);
        print!("\x1b]2;Zora · {harness} · {short}\x07");
        let _ = std::io::stdout().flush();
    }

    let active = is_active(&row.status);

    // Finished Pi / Claude jobs in a real terminal open straight into the interactive agent workflow
    // only when we can reserve the session exclusively, the session is idle, the workspace exists,
    // and original tool restrictions can be preserved.
    if !active
        && !no_open
        && !follow
        && tty
        && let Some((launch, reservation)) = try_prepare_interactive(&db, &row, &info, &config)
    {
        return exec_interactive(launch, reservation, info.workspace.as_deref(), wait);
    }

    print_header(&row, &info, active || follow, color);

    let neighbors = row
        .session_id
        .as_deref()
        .and_then(|sid| {
            Store::open(&db, true)
                .and_then(|s| s.session_neighbor_bounds(sid, &row.id, row.captured_at))
                .ok()
        })
        .unwrap_or((None, None));
    let mut state = StreamState::new(row.clone(), info.clone(), neighbors, color);
    let mut current_row = row;
    let mut pruned = false;

    // Initial read of whatever trace exists already, refreshing DB bounds after reading JSONL so
    // any completion or follow-up that wrote to the shared session file is already reflected.
    state.poll_with_db(&db, &mut current_row, &mut pruned);

    if active || follow {
        let mut final_drain = false;
        loop {
            std::thread::sleep(POLL_INTERVAL);
            state.poll_with_db(&db, &mut current_row, &mut pruned);
            if pruned || !is_active(&current_row.status) {
                if final_drain {
                    break;
                }
                final_drain = true;
            }
        }
    }

    // Drain any remaining bytes and flush partial UTF-8 sequences cleanly.
    state.finish(&db, &mut current_row, &mut pruned);
    print_footer(
        &current_row,
        state.printed_any(),
        state.raw_truncated(),
        pruned,
        color,
    );

    if wait && tty {
        if !no_open
            && session_is_idle(&db, &current_row)
            && interactive_session_launch(&current_row, &info, &config).is_some()
        {
            let label = match info.kind.as_str() {
                "pi" => "Pi",
                "claude" => "Claude",
                _ => &current_row.harness,
            };
            print!(
                "\n{}Press [Enter] to open interactive {} session, or [q] + Enter to close: {}",
                if color { "\x1b[2m" } else { "" },
                sanitize_title(label),
                if color { "\x1b[0m" } else { "" }
            );
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).is_ok() {
                let ans = line.trim().to_ascii_lowercase();
                if ans.is_empty() || ans == "o" || ans == "p" || ans == "y" {
                    // Re-check and reserve the session at confirmation time so a voice follow-up
                    // started while waiting for Enter cannot race with interactive editing.
                    if let Some((launch, reservation)) =
                        try_prepare_interactive(&db, &current_row, &info, &config)
                    {
                        return exec_interactive(
                            launch,
                            reservation,
                            info.workspace.as_deref(),
                            false,
                        );
                    }
                    eprintln!(
                        "zorad: session is now busy or unavailable; keeping trace read-only."
                    );
                    wait_for_close();
                }
            }
            return 0;
        }
        wait_for_close();
    }
    0
}

fn is_active(status: &str) -> bool {
    matches!(status, "queued" | "starting" | "running")
}

/// Interactive handoff is safe only when the selected row is terminal (not active or ambiguous)
/// and no other job sharing its `session_id` is still active or ambiguous. Fails closed on DB errors.
fn session_is_idle(db: &Path, row: &CommandRow) -> bool {
    if is_active(&row.status) || row.status == "ambiguous" {
        return false;
    }
    let Some(sid) = row.session_id.as_deref().filter(|s| !s.is_empty()) else {
        return true;
    };
    Store::open(db, true)
        .and_then(|s| s.session_has_non_final_job(sid))
        .map(|busy| !busy)
        .unwrap_or(false)
}

fn is_interactive_tty() -> bool {
    std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
}

fn wait_for_close() {
    print!("\nPress Enter to close… ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
}

fn load_config_best_effort(path: Option<PathBuf>) -> Config {
    let p = path.unwrap_or_else(Config::default_path);
    Config::load(&p).unwrap_or_default()
}

#[derive(Clone)]
struct JobContext {
    kind: String,
    executable: String,
    workspace: Option<String>,
    env: Vec<(String, String)>,
    pi_session_dir: Option<PathBuf>,
    pi_agent_dir: Option<PathBuf>,
    claude_config_dir: Option<PathBuf>,
    recorded_meta: Option<TraceMeta>,
}

fn resolve_job_context(row: &CommandRow, config: &Config) -> JobContext {
    let recorded_meta = row
        .trace_meta
        .as_deref()
        .and_then(|raw| serde_json::from_str::<TraceMeta>(raw).ok());
    let harness = config.harnesses.get(&row.harness);
    let ws = row
        .workspace
        .clone()
        .filter(|w| !w.trim().is_empty())
        .or_else(|| {
            harness.and_then(|h| {
                let expanded = expand_tilde(&h.workspace);
                (!expanded.trim().is_empty()).then_some(expanded)
            })
        });
    let env: Vec<(String, String)> = harness
        .map(|h| h.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let (fallback_pi_sd, fallback_pi_ad, fallback_claude_cd) = if let Some(h) = harness {
        let (sd, ad) = extract_pi_storage_dirs(h, ws.as_deref());
        let cd = extract_claude_config_dir(h, ws.as_deref());
        (sd, ad, cd)
    } else {
        let ad = env_dir_override(None, "PI_CODING_AGENT_DIR", ws.as_deref());
        let sd = env_dir_override(None, "PI_CODING_AGENT_SESSION_DIR", ws.as_deref())
            .or_else(|| read_pi_settings_session_dir(ws.as_deref(), ad.as_deref()));
        let cd = env_dir_override(None, "CLAUDE_CONFIG_DIR", ws.as_deref());
        (sd, ad, cd)
    };

    let kind = recorded_meta
        .as_ref()
        .filter(|m| !m.kind.is_empty())
        .map(|m| m.kind.clone())
        .or_else(|| harness.map(|h| h.kind.clone()))
        .unwrap_or_else(|| match row.harness.as_str() {
            "pi" | "claude" | "codex" | "agy" => row.harness.clone(),
            _ => "argv".to_string(),
        });
    let executable = recorded_meta
        .as_ref()
        .filter(|m| !m.executable.is_empty())
        .map(|m| m.executable.clone())
        .or_else(|| harness.map(|h| h.program().to_string()))
        .unwrap_or_else(|| row.harness.clone());

    let pi_session_dir = recorded_meta
        .as_ref()
        .and_then(|m| m.pi_session_dir.as_deref())
        .map(PathBuf::from)
        .or(fallback_pi_sd);
    let pi_agent_dir = recorded_meta
        .as_ref()
        .and_then(|m| m.pi_agent_dir.as_deref())
        .map(PathBuf::from)
        .or(fallback_pi_ad);
    let claude_config_dir = recorded_meta
        .as_ref()
        .and_then(|m| m.claude_config_dir.as_deref())
        .map(PathBuf::from)
        .or(fallback_claude_cd);

    JobContext {
        kind,
        executable,
        workspace: ws,
        env,
        pi_session_dir,
        pi_agent_dir,
        claude_config_dir,
        recorded_meta,
    }
}

fn resolve_dir_value(raw: &str, workspace: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = PathBuf::from(expand_tilde(trimmed));
    if expanded.is_absolute() {
        Some(expanded)
    } else if let Some(ws) = workspace {
        Some(Path::new(ws).join(expanded))
    } else {
        Some(expanded)
    }
}

fn env_dir_override(h: Option<&Harness>, var: &str, workspace: Option<&str>) -> Option<PathBuf> {
    if let Some(val) = h.and_then(|h| h.env.get(var)) {
        return resolve_dir_value(val, workspace);
    }
    let val = std::env::var(var).ok()?;
    resolve_dir_value(&val, workspace)
}

fn extract_flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut found = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == flag {
            if let Some(val) = it.next() {
                found = Some(val.clone());
            }
        } else if let Some(rest) = arg.strip_prefix(flag)
            && let Some(val) = rest.strip_prefix('=')
        {
            found = Some(val.to_string());
        }
    }
    found
}

fn read_pi_settings_session_dir(
    workspace: Option<&str>,
    agent_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(ws) = workspace {
        candidates.push(Path::new(ws).join(".pi").join("settings.json"));
    }
    if let Some(ad) = agent_dir {
        candidates.push(ad.join("settings.json"));
    } else if let Some(home) = home_dir() {
        candidates.push(home.join(".pi").join("agent").join("settings.json"));
    }
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(dir) = v.get("sessionDir").and_then(|d| d.as_str())
            && let Some(resolved) = resolve_dir_value(dir, workspace)
        {
            return Some(resolved);
        }
    }
    None
}

fn extract_pi_storage_dirs(
    h: &Harness,
    workspace: Option<&str>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let agent_dir = extract_flag_value(&h.extra_args, "--agent-dir")
        .or_else(|| extract_flag_value(&h.args, "--agent-dir"))
        .and_then(|v| resolve_dir_value(&v, workspace))
        .or_else(|| env_dir_override(Some(h), "PI_CODING_AGENT_DIR", workspace));
    let session_dir = extract_flag_value(&h.extra_args, "--session-dir")
        .or_else(|| extract_flag_value(&h.args, "--session-dir"))
        .and_then(|v| resolve_dir_value(&v, workspace))
        .or_else(|| env_dir_override(Some(h), "PI_CODING_AGENT_SESSION_DIR", workspace))
        .or_else(|| read_pi_settings_session_dir(workspace, agent_dir.as_deref()));
    (session_dir, agent_dir)
}

fn extract_claude_config_dir(h: &Harness, workspace: Option<&str>) -> Option<PathBuf> {
    env_dir_override(Some(h), "CLAUDE_CONFIG_DIR", workspace)
}

struct InteractiveLaunch {
    argv: Vec<String>,
    search_path: Vec<String>,
    env: Vec<(String, String)>,
}

fn daemon_search_path(config: &Config) -> Vec<String> {
    shell_path::merge(&config.search_path(), &shell_path::user_path_blocking())
}

/// Atomically reserves the session lock and verifies the session is still idle before returning
/// the interactive launch specification.
fn try_prepare_interactive(
    db: &Path,
    row: &CommandRow,
    info: &JobContext,
    config: &Config,
) -> Option<(InteractiveLaunch, os::SessionReservation)> {
    let session = row.session_id.as_deref().filter(|s| valid_session_id(s))?;
    let launch = interactive_session_launch(row, info, config)?;
    let reservation = os::try_reserve_session(&jobs::sessions_dir(), session).ok()?;
    // Re-check DB state AFTER acquiring the lock so a daemon job started just before the lock
    // was taken prevents opening a second writer.
    let fresh = Store::open(db, true)
        .and_then(|s| s.command_by_id(&row.id))
        .ok()??;
    if !session_is_idle(db, &fresh) {
        return None;
    }
    Some((launch, reservation))
}

fn set_env_var(env: &mut Vec<(String, String)>, key: &str, val: String) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k == key) {
        *existing = val;
    } else {
        env.push((key.to_string(), val));
    }
}

/// Interactive agent launch spec for opening a finished session in its native TUI.
/// Requires the recorded workspace directory to exist and allowlisted `TraceMeta` (`replay_safe`)
/// so original tool and permission restrictions (including read-only `answer me` turns) are always preserved.
fn interactive_session_launch(
    row: &CommandRow,
    info: &JobContext,
    config: &Config,
) -> Option<InteractiveLaunch> {
    let session = row.session_id.as_deref().filter(|s| valid_session_id(s))?;
    let ws = info
        .workspace
        .as_deref()
        .filter(|w| Path::new(w).is_dir())?;
    // Without persisted, allowlist-verified `TraceMeta` we cannot guarantee tool/permission
    // restrictions are preserved; fall back to the read-only trace viewer.
    let meta = info.recorded_meta.as_ref().filter(|m| m.replay_safe)?;
    match info.kind.as_str() {
        "pi" => {
            let session_path = status::pi_session_in(
                session,
                ws,
                info.pi_session_dir.as_deref(),
                info.pi_agent_dir.as_deref(),
            )?;
            let search_path = daemon_search_path(config);
            let mut argv = resolve_command(&info.executable, &search_path).ok()?;
            // Replay original allowlisted non-secret flags (preserving `--tools read --no-mcp`,
            // `--session-dir`, `--agent-dir`, `--model`, etc.).
            argv.extend(meta.replay_args.iter().cloned());
            if meta.read_only {
                if !argv
                    .iter()
                    .any(|a| a == "--tools" || a.starts_with("--tools="))
                {
                    argv.extend(["--tools".to_string(), "read".to_string()]);
                }
                if !argv.iter().any(|a| a == "--no-mcp") {
                    argv.push("--no-mcp".to_string());
                }
            }
            argv.push("--session".to_string());
            argv.push(session_path.to_string_lossy().into_owned());
            let mut env = info.env.clone();
            if let Some(dir) = &info.pi_agent_dir
                && !argv
                    .iter()
                    .any(|a| a == "--agent-dir" || a.starts_with("--agent-dir="))
            {
                set_env_var(
                    &mut env,
                    "PI_CODING_AGENT_DIR",
                    dir.to_string_lossy().into_owned(),
                );
            }
            Some(InteractiveLaunch {
                argv,
                search_path,
                env,
            })
        }
        "claude" => {
            // Only hand off to `claude --resume` if Claude actually created a session file on disk.
            let _session_path = claude_session_in(session, ws, info.claude_config_dir.as_deref())?;
            let search_path = daemon_search_path(config);
            let mut argv = resolve_command(&info.executable, &search_path).ok()?;
            argv.extend(meta.replay_args.iter().cloned());
            if meta.read_only
                && !argv
                    .iter()
                    .any(|a| a == "--permission-mode" || a.starts_with("--permission-mode="))
            {
                argv.extend(["--permission-mode".to_string(), "plan".to_string()]);
            }
            argv.push("--resume".to_string());
            argv.push(session.to_string());
            let mut env = info.env.clone();
            if let Some(dir) = &info.claude_config_dir {
                set_env_var(
                    &mut env,
                    "CLAUDE_CONFIG_DIR",
                    dir.to_string_lossy().into_owned(),
                );
            }
            Some(InteractiveLaunch {
                argv,
                search_path,
                env,
            })
        }
        _ => None,
    }
}

fn valid_session_id(session: &str) -> bool {
    !session.is_empty()
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Encodes a workspace path into Claude Code's portable project folder name (`/` / `\` / `:` → `-`,
/// stripping any Windows `\\?\` verbatim prefix so the folder name never contains `?` or `:`).
pub fn claude_project_folder(workspace: &str) -> Option<String> {
    if workspace.trim().is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(workspace)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| workspace.to_string());
    let cleaned = status::strip_verbatim_prefix(&resolved);
    let encoded: String = cleaned
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            _ => c,
        })
        .collect();
    (!encoded.is_empty()).then_some(encoded)
}

/// Claude Code session JSONL path (`<config-dir>/projects/<encoded-workspace>/<session>.jsonl`),
/// with a bounded fallback scan across `<config-dir>/projects/*/<session>.jsonl` for UUID matches.
pub fn claude_session_in(
    session: &str,
    workspace: &str,
    config_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !valid_session_id(session) {
        return None;
    }
    let projects_root = match config_dir {
        Some(dir) => dir.join("projects"),
        None => home_dir()?.join(".claude").join("projects"),
    };
    let filename = format!("{session}.jsonl");
    if let Some(encoded) = claude_project_folder(workspace) {
        let direct = projects_root.join(encoded).join(&filename);
        if direct.is_file() {
            return Some(direct);
        }
    }
    // Fallback: match the unique session UUID across project folders (handles platform-specific
    // encodings of punctuation/spaces without failing on Windows).
    let entries = std::fs::read_dir(&projects_root).ok()?;
    for entry in entries.flatten().take(500) {
        let candidate = entry.path().join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn exec_interactive(
    launch: InteractiveLaunch,
    reservation: os::SessionReservation,
    workspace: Option<&str>,
    wait_on_error: bool,
) -> i32 {
    let Some((prog, args)) = launch.argv.split_first() else {
        return 1;
    };
    let Some(ws) = workspace.filter(|w| Path::new(w).is_dir()) else {
        eprintln!("zorad: job workspace no longer exists");
        if wait_on_error {
            wait_for_close();
        }
        return 1;
    };
    let mut cmd = std::process::Command::new(prog);
    cmd.args(args).current_dir(ws);
    if !launch.search_path.is_empty() {
        cmd.env("PATH", launch.search_path.join(PATH_SEPARATOR));
    }
    for (k, v) in &launch.env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        reservation.preserve_across_exec();
        let err = cmd.exec();
        drop(reservation);
        eprintln!("zorad: cannot launch {prog}: {err}");
        if wait_on_error {
            wait_for_close();
        }
        127
    }
    #[cfg(not(unix))]
    {
        let _keep_reservation = reservation;
        match cmd.status() {
            Ok(s) => s.code().unwrap_or(0),
            Err(err) => {
                eprintln!("zorad: cannot launch {prog}: {err}");
                if wait_on_error {
                    wait_for_close();
                }
                127
            }
        }
    }
}

fn print_header(row: &CommandRow, info: &JobContext, live: bool, color: bool) {
    let short: String = sanitize_title(&row.id).chars().take(8).collect();
    let (bold, dim, accent, reset) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let status_label = sanitize_title(display_status(&row.status, row.summary.as_deref()));
    println!(
        "{bold}Zora{reset} {dim}·{reset} {accent}{}{reset} {dim}·{reset} {} {dim}· {}{reset}",
        sanitize_title(&row.harness),
        status_label,
        short
    );
    println!(
        "{dim}Prompt:{reset}    {}",
        sanitize_terminal_text(row.text.trim())
    );
    if let Some(ws) = &info.workspace {
        println!("{dim}Workspace:{reset} {}", sanitize_terminal_text(ws));
    }
    if let Some(s) = &row.session_id {
        println!("{dim}Session:{reset}   {}", sanitize_terminal_text(s));
    }
    if live {
        println!(
            "{dim}Watching live trace… (Ctrl+C closes this viewer; the job keeps running){reset}"
        );
    }
    println!("{dim}{}{reset}", "─".repeat(64));
    let _ = std::io::stdout().flush();
}

fn print_footer(
    row: &CommandRow,
    printed_any: bool,
    raw_truncated: bool,
    pruned: bool,
    color: bool,
) {
    let (green, yellow, red, dim, reset) = if color {
        ("\x1b[32m", "\x1b[33m", "\x1b[31m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    let cancelled = row.status == "failed" && row.summary.as_deref() == Some("cancelled");
    let summary = row
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    println!("{dim}{}{reset}", "─".repeat(64));
    if pruned && is_active(&row.status) {
        println!("{dim}Job record was pruned by retention.{reset}");
    } else {
        match row.status.as_str() {
            "succeeded" => println!("{green}✓ Finished (succeeded){reset}"),
            _ if cancelled => println!("{yellow}■ Stopped (cancelled){reset}"),
            "failed" => println!("{red}✗ Failed{reset}"),
            other => println!("{dim}Status: {}{reset}", sanitize_title(other)),
        }
    }
    if row.status == "failed" && !cancelled {
        if let Some(s) = summary {
            println!("{red}Reason:{reset} {}", sanitize_terminal_text(s));
        }
    } else if (!printed_any || raw_truncated)
        && let Some(s) = summary
        && !cancelled
    {
        println!("\n{}", sanitize_terminal_text(s));
    } else if !printed_any && !cancelled && !pruned {
        println!("{dim}(No live trace or session file recorded for this execution.){reset}");
    }
    let _ = std::io::stdout().flush();
}

fn display_status<'a>(status: &'a str, summary: Option<&str>) -> &'a str {
    if status == "failed" && summary == Some("cancelled") {
        "stopped"
    } else {
        status
    }
}

/// Escapes non-display control characters so untrusted output cannot inject terminal escape sequences
/// (such as OSC 52 clipboard writes or cursor manipulation) into the viewer.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\x1b' => out.push_str("\\x1b"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else {
                    out.push_str(&format!("\\u{{{:x}}}", code));
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Single-line safe text for terminal titles and compact labels (strips all control characters).
fn sanitize_title(input: &str) -> String {
    input
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Decodes streaming UTF-8 chunks in O(N) time without shifting the buffer on invalid bytes
/// and without corrupting multibyte characters split across reads.
pub fn decode_utf8_streaming(carry: &mut Vec<u8>, chunk: &[u8], flush: bool) -> String {
    let buf = if carry.is_empty() {
        chunk
    } else {
        if !chunk.is_empty() {
            carry.extend_from_slice(chunk);
        }
        carry.as_slice()
    };
    let mut out = String::with_capacity(buf.len());
    let mut pos = 0usize;
    let mut remaining: &[u8] = &[];
    while pos < buf.len() {
        match std::str::from_utf8(&buf[pos..]) {
            Ok(valid) => {
                out.push_str(valid);
                pos = buf.len();
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    // SAFETY: `valid_up_to` guarantees `&buf[pos..pos + valid_len]` is valid UTF-8.
                    let valid = std::str::from_utf8(&buf[pos..pos + valid_len]).unwrap_or_default();
                    out.push_str(valid);
                    pos += valid_len;
                }
                match err.error_len() {
                    Some(invalid_len) => {
                        out.push('\u{FFFD}');
                        pos += invalid_len;
                    }
                    None => {
                        if flush {
                            out.push('\u{FFFD}');
                            pos = buf.len();
                        } else {
                            remaining = &buf[pos..];
                            break;
                        }
                    }
                }
            }
        }
    }
    let tail = remaining.to_vec();
    *carry = tail;
    out
}

struct StreamState {
    row: CommandRow,
    info: JobContext,
    color: bool,
    jsonl_path: Option<PathBuf>,
    jsonl_offset: u64,
    jsonl_partial: Vec<u8>,
    log_path: Option<PathBuf>,
    log_offset: u64,
    log_utf8_carry: Vec<u8>,
    stderr_log_path: Option<PathBuf>,
    stderr_log_offset: u64,
    stderr_utf8_carry: Vec<u8>,
    printed_jsonl: bool,
    printed_log: bool,
    printed_stderr: bool,
    raw_truncated: bool,
    turn_start_ms: Option<i64>,
    turn_end_ms: Option<i64>,
    earlier_skipped: usize,
    earlier_noted: bool,
    later_skipped: usize,
    later_noted: bool,
}

impl StreamState {
    fn new(
        row: CommandRow,
        info: JobContext,
        neighbors: (Option<f64>, Option<f64>),
        color: bool,
    ) -> Self {
        let log_path = jobs::trace_file(&row.id);
        let stderr_log_path = jobs::stderr_trace_file(&row.id);
        let (prev_neighbor, next_neighbor) = neighbors;
        // Use strictly non-overlapping boundaries derived from this turn and adjacent turns on
        // the same session (no padding past a neighbor's timestamp).
        let captured_ms =
            (row.captured_at > 0.0).then_some((row.captured_at * 1000.0).floor() as i64);
        let prev_ms = prev_neighbor
            .filter(|&t| t > 0.0)
            .map(|t| (t * 1000.0).floor() as i64);
        let turn_start_ms = match (captured_ms, prev_ms) {
            (Some(c), Some(p)) => Some(c.max(p)),
            (Some(c), None) => Some(c),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        };
        let finished_ms = row
            .finished_at
            .filter(|&f| f > 0.0)
            .map(|f| (f * 1000.0).ceil() as i64);
        let next_ms = next_neighbor
            .filter(|&t| t > 0.0)
            .map(|t| (t * 1000.0).floor() as i64);
        let turn_end_ms = match (finished_ms, next_ms) {
            (Some(f), Some(n)) => Some(f.min(n)),
            (Some(f), None) => Some(f),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        Self {
            row,
            info,
            color,
            jsonl_path: None,
            jsonl_offset: 0,
            jsonl_partial: Vec::new(),
            log_path,
            log_offset: 0,
            log_utf8_carry: Vec::new(),
            stderr_log_path,
            stderr_log_offset: 0,
            stderr_utf8_carry: Vec::new(),
            printed_jsonl: false,
            printed_log: false,
            printed_stderr: false,
            raw_truncated: false,
            turn_start_ms,
            turn_end_ms,
            earlier_skipped: 0,
            earlier_noted: false,
            later_skipped: 0,
            later_noted: false,
        }
    }

    fn update_bounds(&mut self, updated: &CommandRow, neighbors: (Option<f64>, Option<f64>)) {
        if let Some(f) = updated.finished_at
            && f > 0.0
        {
            let fin = (f * 1000.0).ceil() as i64;
            self.turn_end_ms = Some(self.turn_end_ms.map_or(fin, |cur| cur.min(fin)));
        }
        if let Some(next) = neighbors.1
            && next > 0.0
        {
            let next_ms = (next * 1000.0).floor() as i64;
            self.turn_end_ms = Some(self.turn_end_ms.map_or(next_ms, |cur| cur.min(next_ms)));
        }
    }

    fn refresh_db_bounds(&mut self, db: &Path, current_row: &mut CommandRow, pruned: &mut bool) {
        let Ok(store) = Store::open(db, true) else {
            return;
        };
        match store.command_by_id(&current_row.id) {
            Ok(Some(updated)) => {
                let neighbors = updated
                    .session_id
                    .as_deref()
                    .and_then(|sid| {
                        store
                            .session_neighbor_bounds(sid, &updated.id, updated.captured_at)
                            .ok()
                    })
                    .unwrap_or((None, None));
                self.update_bounds(&updated, neighbors);
                *current_row = updated;
            }
            Ok(None) => {
                *pruned = true;
            }
            Err(_) => {}
        }
    }

    fn printed_any(&self) -> bool {
        self.printed_jsonl || self.printed_log || self.printed_stderr
    }

    fn raw_truncated(&self) -> bool {
        self.raw_truncated
    }

    fn resolve_jsonl(&mut self) {
        if self.jsonl_path.is_some() {
            return;
        }
        let (Some(session), Some(ws)) = (
            self.row.session_id.as_deref(),
            self.info.workspace.as_deref(),
        ) else {
            return;
        };
        self.jsonl_path = match self.info.kind.as_str() {
            "pi" => status::pi_session_in(
                session,
                ws,
                self.info.pi_session_dir.as_deref(),
                self.info.pi_agent_dir.as_deref(),
            ),
            "claude" => claude_session_in(session, ws, self.info.claude_config_dir.as_deref()),
            _ => None,
        };
    }

    /// Reads newly appended JSONL lines FIRST, then refreshes DB turn/neighbor bounds BEFORE
    /// rendering them so follow-up turns on the same session can never leak into this turn's view.
    fn poll_with_db(&mut self, db: &Path, current_row: &mut CommandRow, pruned: &mut bool) {
        self.resolve_jsonl();
        if self.jsonl_path.is_some() {
            let lines = self.read_new_jsonl_lines();
            self.refresh_db_bounds(db, current_row, pruned);
            self.render_jsonl_lines(&lines);
            // Keep streaming stderr diagnostics alongside JSONL so warnings/errors are never hidden.
            self.poll_stderr_log(false);
        } else {
            self.refresh_db_bounds(db, current_row, pruned);
            self.poll_raw_log(false);
        }
    }

    fn finish(&mut self, db: &Path, current_row: &mut CommandRow, pruned: &mut bool) {
        self.poll_with_db(db, current_row, pruned);
        if self.jsonl_path.is_some() {
            self.poll_stderr_log(true);
        }
        if !self.printed_jsonl {
            self.poll_raw_log(true);
        }
        if self.later_skipped > 0 && !self.later_noted {
            self.later_noted = true;
            let (dim, reset) = if self.color {
                ("\x1b[2m", "\x1b[0m")
            } else {
                ("", "")
            };
            println!(
                "{dim}[shared session: {} later follow-up {} omitted]{reset}",
                self.later_skipped,
                if self.later_skipped == 1 {
                    "entry"
                } else {
                    "entries"
                }
            );
            let _ = std::io::stdout().flush();
        }
    }

    fn note_earlier_if_needed(&mut self) {
        if self.earlier_skipped > 0 && !self.earlier_noted {
            self.earlier_noted = true;
            let (dim, reset) = if self.color {
                ("\x1b[2m", "\x1b[0m")
            } else {
                ("", "")
            };
            println!(
                "{dim}[shared session: {} earlier {} from prior turns omitted — open interactive session for full history]{reset}",
                self.earlier_skipped,
                if self.earlier_skipped == 1 {
                    "entry"
                } else {
                    "entries"
                }
            );
        }
    }

    fn process_jsonl_line(&mut self, raw_line: &[u8]) -> bool {
        let line = String::from_utf8_lossy(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return false;
        };
        if let Some(at) = entry_timestamp_ms(&v) {
            if self.turn_start_ms.is_some_and(|start| at < start) {
                if is_displayable_turn_entry(&v) {
                    self.earlier_skipped += 1;
                }
                return false;
            }
            if self.turn_end_ms.is_some_and(|end| at > end) {
                if is_displayable_turn_entry(&v) {
                    self.later_skipped += 1;
                }
                return false;
            }
        } else if self.later_skipped > 0 {
            return false;
        }
        let rendered = match self.info.kind.as_str() {
            "pi" => render_pi_value(&v, self.color),
            "claude" => render_claude_value(&v, self.color),
            _ => None,
        };
        if let Some(out) = rendered {
            self.note_earlier_if_needed();
            println!("{out}");
            self.printed_jsonl = true;
            return true;
        }
        false
    }

    /// Streams JSONL in bounded 64 KiB chunks in O(N) time without shifting the buffer per line,
    /// returning complete raw lines so callers can refresh DB bounds before rendering.
    fn read_new_jsonl_lines(&mut self) -> Vec<Vec<u8>> {
        let Some(path) = self.jsonl_path.clone() else {
            return Vec::new();
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return Vec::new();
        };
        if !meta.is_file() || meta.len() <= self.jsonl_offset {
            return Vec::new();
        }
        let Ok(mut f) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        if f.seek(SeekFrom::Start(self.jsonl_offset)).is_err() {
            return Vec::new();
        }
        let mut lines = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let n = match f.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            self.jsonl_offset += n as u64;
            let data = &chunk[..n];
            let mut pos = 0usize;
            while let Some(rel_nl) = data[pos..].iter().position(|&b| b == b'\n') {
                let end = pos + rel_nl;
                if self.jsonl_partial.is_empty() {
                    lines.push(data[pos..end].to_vec());
                } else {
                    self.jsonl_partial.extend_from_slice(&data[pos..end]);
                    lines.push(std::mem::take(&mut self.jsonl_partial));
                }
                pos = end + 1;
            }
            if pos < data.len() {
                self.jsonl_partial.extend_from_slice(&data[pos..]);
            }
        }
        lines
    }

    fn render_jsonl_lines(&mut self, lines: &[Vec<u8>]) {
        let mut flushed_any = false;
        for line in lines {
            if self.process_jsonl_line(line) {
                flushed_any = true;
            }
        }
        if flushed_any {
            let _ = std::io::stdout().flush();
        }
    }

    fn poll_stderr_log(&mut self, flush: bool) {
        let mut chunk = Vec::new();
        if let Some(path) = self.stderr_log_path.clone()
            && let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta.len() > self.stderr_log_offset
            && let Ok(mut f) = std::fs::File::open(&path)
            && f.seek(SeekFrom::Start(self.stderr_log_offset)).is_ok()
            && f.read_to_end(&mut chunk).is_ok()
            && !chunk.is_empty()
        {
            self.stderr_log_offset += chunk.len() as u64;
        }
        if chunk.is_empty() && (!flush || self.stderr_utf8_carry.is_empty()) {
            return;
        }
        let text = decode_utf8_streaming(&mut self.stderr_utf8_carry, &chunk, flush);
        if text.is_empty() {
            return;
        }
        if text.contains(TRUNCATION_MARKER) {
            self.raw_truncated = true;
        }
        let (dim, reset) = if self.color {
            ("\x1b[2m", "\x1b[0m")
        } else {
            ("", "")
        };
        for line in sanitize_terminal_text(&text).lines() {
            if !line.trim().is_empty() {
                println!("{dim}[stderr] {line}{reset}");
                self.printed_stderr = true;
            }
        }
        let _ = std::io::stdout().flush();
    }

    fn poll_raw_log(&mut self, flush: bool) {
        let mut chunk = Vec::new();
        if let Some(path) = self.log_path.clone()
            && let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta.len() > self.log_offset
            && let Ok(mut f) = std::fs::File::open(&path)
            && f.seek(SeekFrom::Start(self.log_offset)).is_ok()
            && f.read_to_end(&mut chunk).is_ok()
            && !chunk.is_empty()
        {
            self.log_offset += chunk.len() as u64;
        }
        if chunk.is_empty() && (!flush || self.log_utf8_carry.is_empty()) {
            return;
        }
        let text = decode_utf8_streaming(&mut self.log_utf8_carry, &chunk, flush);
        if text.is_empty() {
            return;
        }
        if text.contains(TRUNCATION_MARKER) {
            self.raw_truncated = true;
        }
        print!("{}", sanitize_terminal_text(&text));
        let _ = std::io::stdout().flush();
        self.printed_log = true;
    }
}

fn entry_timestamp_ms(v: &serde_json::Value) -> Option<i64> {
    if let Some(iso) = v["timestamp"].as_str()
        && let Some(ms) = status::iso_millis(iso)
    {
        return Some(ms);
    }
    v["message"]["timestamp"].as_i64()
}

fn is_displayable_turn_entry(v: &serde_json::Value) -> bool {
    match v["type"].as_str().unwrap_or("") {
        "message" => matches!(
            v["message"]["role"].as_str().unwrap_or(""),
            "user" | "assistant" | "toolResult"
        ),
        "user" | "assistant" => true,
        _ => false,
    }
}

/// Renders one Pi session JSONL line into human-readable terminal text, or `None` for non-display metadata.
#[cfg(test)]
pub fn render_pi_line(line: &str, color: bool) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    render_pi_value(&v, color)
}

fn render_pi_value(v: &serde_json::Value, color: bool) -> Option<String> {
    let (bold, dim, cyan, green, red, reset) = if color {
        (
            "\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };

    match v["type"].as_str()? {
        "model_change" => {
            let provider = sanitize_title(v["provider"].as_str().unwrap_or(""));
            let model = sanitize_title(v["modelId"].as_str().unwrap_or(""));
            if model.is_empty() {
                None
            } else if provider.is_empty() {
                Some(format!("{dim}model: {model}{reset}"))
            } else {
                Some(format!("{dim}model: {provider}/{model}{reset}"))
            }
        }
        "compaction" => Some(format!("{dim}[session compacted]{reset}")),
        "message" => {
            let msg = &v["message"];
            let role = msg["role"].as_str().unwrap_or("");
            match role {
                "user" => {
                    let text = sanitize_terminal_text(&extract_text_blocks(&msg["content"]));
                    (!text.is_empty()).then(|| format!("\n{bold}❯ {text}{reset}"))
                }
                "assistant" => {
                    let mut parts = Vec::new();
                    if let Some(items) = msg["content"].as_array() {
                        for item in items {
                            match item["type"].as_str().unwrap_or("") {
                                "thinking" => {
                                    let t = sanitize_terminal_text(
                                        item["thinking"].as_str().unwrap_or("").trim(),
                                    );
                                    if !t.is_empty() {
                                        parts.push(format!(
                                            "{dim}[thinking] {}{reset}",
                                            indent_multiline(&t, "  ")
                                        ));
                                    }
                                }
                                "toolCall" => {
                                    let name = item["name"].as_str().unwrap_or("tool");
                                    let summary = sanitize_terminal_text(&format_tool_call(
                                        name,
                                        &item["arguments"],
                                    ));
                                    parts.push(format!("{cyan}{bold}▸ {summary}{reset}"));
                                }
                                "text" => {
                                    let t = sanitize_terminal_text(
                                        item["text"].as_str().unwrap_or("").trim(),
                                    );
                                    if !t.is_empty() {
                                        parts.push(format!("{green}{t}{reset}"));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(err) = msg["errorMessage"].as_str().map(str::trim)
                        && !err.is_empty()
                    {
                        parts.push(format!("{red}✗ {}{reset}", sanitize_terminal_text(err)));
                    }
                    (!parts.is_empty()).then(|| parts.join("\n"))
                }
                "toolResult" => {
                    let tool = sanitize_title(msg["toolName"].as_str().unwrap_or("tool"));
                    let is_err = msg["isError"].as_bool().unwrap_or(false);
                    let raw = extract_text_blocks(&msg["content"]);
                    if raw.is_empty() && !is_err {
                        return None;
                    }
                    let clipped = sanitize_terminal_text(&clip_tool_output(&raw));
                    if is_err {
                        Some(format!(
                            "{red}  ✗ {tool}:{reset}\n{}",
                            indent_all(&clipped, "    ")
                        ))
                    } else {
                        Some(format!(
                            "{dim}  ↳ {tool}:{reset}\n{dim}{}{reset}",
                            indent_all(&clipped, "    ")
                        ))
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Renders one Claude Code session JSONL line into human-readable terminal text.
#[cfg(test)]
pub fn render_claude_line(line: &str, color: bool) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    render_claude_value(&v, color)
}

fn render_claude_value(v: &serde_json::Value, color: bool) -> Option<String> {
    let (bold, dim, cyan, green, red, reset) = if color {
        (
            "\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    let msg = &v["message"];
    match v["type"].as_str()? {
        "assistant" => {
            let mut parts = Vec::new();
            if let Some(items) = msg["content"].as_array() {
                for item in items {
                    match item["type"].as_str().unwrap_or("") {
                        "thinking" => {
                            let t = sanitize_terminal_text(
                                item["thinking"].as_str().unwrap_or("").trim(),
                            );
                            if !t.is_empty() {
                                parts.push(format!(
                                    "{dim}[thinking] {}{reset}",
                                    indent_multiline(&t, "  ")
                                ));
                            }
                        }
                        "tool_use" => {
                            let name = item["name"].as_str().unwrap_or("tool");
                            let summary =
                                sanitize_terminal_text(&format_tool_call(name, &item["input"]));
                            parts.push(format!("{cyan}{bold}▸ {summary}{reset}"));
                        }
                        "text" => {
                            let t =
                                sanitize_terminal_text(item["text"].as_str().unwrap_or("").trim());
                            if !t.is_empty() {
                                parts.push(format!("{green}{t}{reset}"));
                            }
                        }
                        _ => {}
                    }
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        "user" => {
            if let Some(items) = msg["content"].as_array() {
                let mut parts = Vec::new();
                for item in items {
                    if item["type"].as_str() == Some("tool_result") {
                        let is_err = item["is_error"].as_bool().unwrap_or(false);
                        let raw = extract_text_blocks(&item["content"]);
                        if raw.is_empty() && !is_err {
                            continue;
                        }
                        let clipped = sanitize_terminal_text(&clip_tool_output(&raw));
                        if is_err {
                            parts.push(format!(
                                "{red}  ✗ tool error:{reset}\n{}",
                                indent_all(&clipped, "    ")
                            ));
                        } else {
                            parts.push(format!(
                                "{dim}  ↳ result:\n{}{reset}",
                                indent_all(&clipped, "    ")
                            ));
                        }
                    }
                }
                if !parts.is_empty() {
                    return Some(parts.join("\n"));
                }
            }
            let text = sanitize_terminal_text(&extract_text_blocks(&msg["content"]));
            (!text.is_empty()).then(|| format!("\n{bold}❯ {text}{reset}"))
        }
        _ => None,
    }
}

fn extract_text_blocks(content: &serde_json::Value) -> String {
    if let Some(s) = content.as_str() {
        return s.trim().to_string();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if item["type"].as_str() == Some("text")
            && let Some(t) = item["text"].as_str()
        {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
    }
    out.join("\n")
}

fn format_tool_call(name: &str, args: &serde_json::Value) -> String {
    let lower = name.to_ascii_lowercase();
    if lower == "bash"
        && let Some(cmd) = args["command"].as_str()
    {
        return format!("$ {}", clamp_chars(cmd.trim(), MAX_TOOL_ARGS_CHARS));
    }
    if matches!(lower.as_str(), "read" | "edit" | "write")
        && let Some(path) = args["path"].as_str().or_else(|| args["file_path"].as_str())
    {
        return format!("{name} {path}");
    }
    if args.is_null() || args.as_object().is_some_and(|m| m.is_empty()) {
        return name.to_string();
    }
    let serialized = serde_json::to_string(args).unwrap_or_default();
    format!("{name} {}", clamp_chars(&serialized, MAX_TOOL_ARGS_CHARS))
}

fn clip_tool_output(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let total_lines = lines.len();
    let kept = if total_lines > MAX_TOOL_RESULT_LINES {
        let mut s = lines[..MAX_TOOL_RESULT_LINES].join("\n");
        s.push_str(&format!(
            "\n… ({} more lines)",
            total_lines - MAX_TOOL_RESULT_LINES
        ));
        s
    } else {
        raw.to_string()
    };
    clamp_chars(&kept, MAX_TOOL_RESULT_CHARS)
}

fn clamp_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

fn indent_multiline(s: &str, prefix: &str) -> String {
    let mut lines = s.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let mut out = first.to_string();
    for l in lines {
        out.push('\n');
        out.push_str(prefix);
        out.push_str(l);
    }
    out
}

fn indent_all(s: &str, prefix: &str) -> String {
    s.lines()
        .map(|l| format!("{prefix}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_pi_thinking_tool_call_result_and_reply() {
        let assistant = serde_json::json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Checking spotify"},
                    {"type": "toolCall", "name": "bash", "arguments": {"command": "playerctl status"}},
                    {"type": "text", "text": "Playing now."}
                ]
            }
        })
        .to_string();
        let out = render_pi_line(&assistant, false).unwrap();
        assert!(out.contains("[thinking] Checking spotify"), "{out}");
        assert!(out.contains("▸ $ playerctl status"), "{out}");
        assert!(out.contains("Playing now."), "{out}");

        let result = serde_json::json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "toolName": "bash",
                "isError": false,
                "content": [{"type": "text", "text": "Playing"}]
            }
        })
        .to_string();
        let out = render_pi_line(&result, false).unwrap();
        assert!(out.contains("↳ bash:"), "{out}");
        assert!(out.contains("Playing"), "{out}");

        let aborted = serde_json::json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [],
                "errorMessage": "The operation was aborted."
            }
        })
        .to_string();
        let out = render_pi_line(&aborted, false).unwrap();
        assert!(out.contains("✗ The operation was aborted."), "{out}");
    }

    #[test]
    fn escapes_terminal_control_sequences_in_untrusted_trace_content() {
        let payload = "hello \x1b]52;c;ZXZpbA==\x07world\x1b[2J\x08\nnext\tline";
        let safe = sanitize_terminal_text(payload);
        assert!(!safe.contains('\x1b'), "{safe:?}");
        assert!(!safe.contains('\x07'), "{safe:?}");
        assert!(!safe.contains('\x08'), "{safe:?}");
        assert!(safe.contains("\\x1b]52;c;ZXZpbA==\\x07world"), "{safe}");
        assert!(safe.contains("\nnext\tline"), "{safe}");
    }

    #[test]
    fn preserves_multibyte_utf8_across_streaming_chunks() {
        let text = "Zażółć gęślą jaźń — 🚀";
        let bytes = text.as_bytes();
        let mut carry = Vec::new();
        let mut decoded = String::new();
        // Split on every single byte to exercise every UTF-8 boundary.
        for b in bytes {
            decoded.push_str(&decode_utf8_streaming(&mut carry, &[*b], false));
        }
        decoded.push_str(&decode_utf8_streaming(&mut carry, &[], true));
        assert_eq!(decoded, text);
        assert!(carry.is_empty());
    }

    #[test]
    fn clips_long_tool_output_with_line_count() {
        let many = (1..=45)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let clipped = clip_tool_output(&many);
        assert!(clipped.contains("line 1"));
        assert!(clipped.contains("line 30"));
        assert!(!clipped.contains("line 31"));
        assert!(clipped.contains("15 more lines"), "{clipped}");
    }

    #[test]
    fn renders_claude_tool_use_and_result() {
        let assistant = serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "tool_use", "name": "Read", "input": {"file_path": "src/main.rs"}}
                ]
            }
        })
        .to_string();
        let out = render_claude_line(&assistant, false).unwrap();
        assert!(out.contains("▸ Read src/main.rs"), "{out}");
    }

    #[test]
    fn claude_handoff_requires_existing_session_file() {
        let tmp = std::env::temp_dir().join(format!("zora-claude-{}", uuid::Uuid::new_v4()));
        let ws = tmp.join("ws");
        let cfg_dir = tmp.join("claude-cfg");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let session = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        assert!(claude_session_in(session, ws.to_str().unwrap(), Some(&cfg_dir)).is_none());

        // Fixture uses an independent portable folder name (no `?` or `:` on Windows) to verify
        // both direct lookup and fallback UUID discovery across platforms.
        let sess_file = cfg_dir
            .join("projects")
            .join("project-fixture-dir")
            .join(format!("{session}.jsonl"));
        std::fs::create_dir_all(sess_file.parent().unwrap()).unwrap();
        std::fs::write(&sess_file, "{}\n").unwrap();
        assert_eq!(
            claude_session_in(session, ws.to_str().unwrap(), Some(&cfg_dir)),
            Some(sess_file)
        );
        assert_eq!(
            claude_project_folder(r"\\?\C:\work\repo").as_deref(),
            Some("C--work-repo")
        );
        assert_eq!(
            status::pi_workspace_folder(r"\\?\C:\work\repo").as_deref(),
            Some("--C--work-repo--")
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extracts_custom_pi_session_and_agent_dirs_from_harness_and_settings() {
        let tmp = std::env::temp_dir().join(format!("zora-pi-cfg-{}", uuid::Uuid::new_v4()));
        let ws = tmp.join("ws");
        let pi_agent = tmp.join("pi-agent");
        let env_sess = tmp.join("env-sess");
        std::fs::create_dir_all(ws.join(".pi")).unwrap();
        std::fs::write(
            ws.join(".pi/settings.json"),
            r#"{"sessionDir": "./from-settings"}"#,
        )
        .unwrap();

        let mut h = Harness {
            kind: "pi".into(),
            extra_args: vec![
                "--session-dir".into(),
                "./custom-sessions".into(),
                format!("--agent-dir={}", pi_agent.display()),
            ],
            ..Harness::default()
        };
        // Explicit --session-dir flag wins over settings.json.
        let (sd, ad) = extract_pi_storage_dirs(&h, Some(ws.to_str().unwrap()));
        assert_eq!(sd, Some(ws.join("./custom-sessions")));
        assert_eq!(ad, Some(pi_agent));

        // Env var wins over settings.json.
        h.extra_args.clear();
        h.env.insert(
            "PI_CODING_AGENT_SESSION_DIR".into(),
            env_sess.to_string_lossy().into_owned(),
        );
        let (sd2, _) = extract_pi_storage_dirs(&h, Some(ws.to_str().unwrap()));
        assert_eq!(sd2, Some(env_sess));

        // Without flag or env, Pi's settings.json sessionDir is honored.
        h.env.clear();
        let (sd3, _) = extract_pi_storage_dirs(&h, Some(ws.to_str().unwrap()));
        assert_eq!(sd3, Some(ws.join("./from-settings")));
        // Root workspace encodes to Pi's `----`.
        assert_eq!(status::pi_workspace_folder("/").as_deref(), Some("----"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn replay_args_allowlists_safe_flags_and_rejects_secrets_or_unknown_flags() {
        let pi_spec = HarnessSpec {
            id: "pi".into(),
            kind: "pi".into(),
            workspace: "/tmp".into(),
            executable: "pi".into(),
            args: vec![
                "--append-system-prompt".into(),
                "secret system".into(),
                "--tools".into(),
                "read".into(),
                "--no-mcp".into(),
                "--session-id".into(),
                "sess-1".into(),
                "--model".into(),
                "sonnet".into(),
                "--thinking".into(),
                "high".into(),
                "-p".into(),
                "{prompt}".into(),
            ],
            env: vec![("PI_CODING_AGENT_DIR".into(), "/tmp/my-agent".into())],
            answer: zora_core::harness::Answer::Stdout,
            dry_run: false,
            base: vec![],
            system: vec![],
        };
        let raw = serialize_job_meta(&pi_spec, "/tmp", true);
        assert!(!raw.contains("secret system"), "{raw}");
        let meta: TraceMeta = serde_json::from_str(&raw).unwrap();
        assert!(meta.read_only);
        assert!(meta.replay_safe);
        assert_eq!(
            meta.replay_args,
            vec![
                "--tools",
                "read",
                "--no-mcp",
                "--model",
                "sonnet",
                "--thinking",
                "high"
            ]
        );
        // Env-based PI_CODING_AGENT_DIR is preserved in storage metadata, NOT synthesized as a flag.
        assert!(!meta.replay_args.iter().any(|a| a == "--agent-dir"));
        assert_eq!(meta.pi_agent_dir.as_deref(), Some("/tmp/my-agent"));

        // Claude variadic `--allowedTools` and `--permission-mode` are allowlisted cleanly.
        let claude_spec = HarnessSpec {
            id: "claude".into(),
            kind: "claude".into(),
            workspace: "/tmp".into(),
            executable: "claude".into(),
            args: vec![
                "--append-system-prompt".into(),
                "prompt".into(),
                "--session-id".into(),
                "sess-2".into(),
                "-p".into(),
                "{prompt}".into(),
                "--output-format".into(),
                "text".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
                "--allowedTools".into(),
                "Read".into(),
                "Bash".into(),
            ],
            env: vec![],
            answer: zora_core::harness::Answer::Claude,
            dry_run: false,
            base: vec![],
            system: vec![],
        };
        let claude_meta: TraceMeta =
            serde_json::from_str(&serialize_job_meta(&claude_spec, "/tmp", false)).unwrap();
        assert!(claude_meta.replay_safe);
        assert_eq!(
            claude_meta.replay_args,
            vec![
                "--permission-mode",
                "acceptEdits",
                "--allowedTools",
                "Read",
                "Bash"
            ]
        );

        // Secret-bearing or unknown flags (`--settings`, `--mcp-config`, `--api-key`) are NEVER
        // persisted into SQLite and disable interactive replay (`replay_safe == false`).
        for bad_args in [
            vec![
                "--settings",
                r#"{"env":{"TOKEN":"topsecret"}}"#,
                "-p",
                "{prompt}",
            ],
            vec![
                "--mcp-config",
                r#"{"headers":{"Authorization":"Bearer secret"}}"#,
                "-p",
                "{prompt}",
            ],
            vec!["--api-key", "sk-super-secret", "-p", "{prompt}"],
        ] {
            let mut spec = claude_spec.clone();
            spec.args = bad_args.into_iter().map(String::from).collect();
            let serialized = serialize_job_meta(&spec, "/tmp", false);
            assert!(!serialized.contains("topsecret"), "{serialized}");
            assert!(!serialized.contains("Bearer secret"), "{serialized}");
            assert!(!serialized.contains("sk-super-secret"), "{serialized}");
            let parsed: TraceMeta = serde_json::from_str(&serialized).unwrap();
            assert!(!parsed.replay_safe);
            assert!(parsed.replay_args.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_interactive_launch_passes_recorded_config_dir_and_respects_replay_safe() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("zora-claude-env-{}", uuid::Uuid::new_v4()));
        let ws = tmp.join("ws");
        let cfg_dir = tmp.join("recorded-claude-cfg");
        let bin_dir = tmp.join("bin");
        let fake_claude = bin_dir.join("claude");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session = "55555555-6666-4777-8888-999999999999";
        let sess_file = cfg_dir
            .join("projects")
            .join("project-fixture")
            .join(format!("{session}.jsonl"));
        std::fs::create_dir_all(sess_file.parent().unwrap()).unwrap();
        std::fs::write(&sess_file, "{}\n").unwrap();

        let make_row = |replay_safe: bool| CommandRow {
            id: "job-claude".into(),
            captured_at: 100.0,
            text: "hi".into(),
            harness: "claude".into(),
            status: "succeeded".into(),
            exit_code: Some(0),
            finished_at: Some(101.0),
            summary: Some("ok".into()),
            session_id: Some(session.into()),
            workspace: Some(ws.to_string_lossy().into_owned()),
            trace_meta: Some(
                serde_json::to_string(&TraceMeta {
                    kind: "claude".into(),
                    executable: fake_claude.to_string_lossy().into_owned(),
                    read_only: false,
                    replay_safe,
                    replay_args: vec!["--permission-mode".into(), "acceptEdits".into()],
                    pi_session_dir: None,
                    pi_agent_dir: None,
                    claude_config_dir: Some(cfg_dir.to_string_lossy().into_owned()),
                })
                .unwrap(),
            ),
        };

        let cfg = Config::default();
        let unsafe_row = make_row(false);
        let unsafe_info = resolve_job_context(&unsafe_row, &cfg);
        assert!(interactive_session_launch(&unsafe_row, &unsafe_info, &cfg).is_none());

        let safe_row = make_row(true);
        let safe_info = resolve_job_context(&safe_row, &cfg);
        let launch = interactive_session_launch(&safe_row, &safe_info, &cfg).unwrap();
        assert!(
            launch
                .env
                .iter()
                .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == cfg_dir.to_str().unwrap()),
            "expected recorded CLAUDE_CONFIG_DIR in child env: {:?}",
            launch.env
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn interactive_handoff_refuses_deleted_workspace_and_missing_meta() {
        let tmp = std::env::temp_dir().join(format!("zora-ws-gone-{}", uuid::Uuid::new_v4()));
        let missing_ws = tmp.join("deleted-checkout");
        let row = CommandRow {
            id: "job-1".into(),
            captured_at: 100.0,
            text: "hi".into(),
            harness: "pi".into(),
            status: "succeeded".into(),
            exit_code: Some(0),
            finished_at: Some(101.0),
            summary: Some("ok".into()),
            session_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into()),
            workspace: Some(missing_ws.to_string_lossy().into_owned()),
            trace_meta: Some(
                serde_json::to_string(&TraceMeta {
                    kind: "pi".into(),
                    executable: "pi".into(),
                    read_only: false,
                    replay_safe: true,
                    replay_args: vec![],
                    ..TraceMeta::default()
                })
                .unwrap(),
            ),
        };
        let cfg = Config::default();
        let info = resolve_job_context(&row, &cfg);
        assert!(interactive_session_launch(&row, &info, &cfg).is_none());
    }

    #[test]
    fn decode_utf8_streaming_handles_large_invalid_binary_linearly() {
        let junk = vec![0xffu8; 64 * 1024];
        let mut carry = Vec::new();
        let out = decode_utf8_streaming(&mut carry, &junk, true);
        assert_eq!(out.chars().count(), 64 * 1024);
        assert!(carry.is_empty());
    }

    #[test]
    fn session_reservation_prevents_concurrent_writers() {
        let tmp = std::env::temp_dir().join(format!("zora-lock-{}", uuid::Uuid::new_v4()));
        let locks = tmp.join("sessions");
        let sid = "44444444-5555-4666-8777-888888888888";
        let guard = os::try_reserve_session(&locks, sid).unwrap();
        assert_eq!(
            os::try_reserve_session(&locks, sid).err(),
            Some(os::ReserveError::Busy)
        );
        drop(guard);
        assert!(os::try_reserve_session(&locks, sid).is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn session_idle_blocks_interactive_handoff_while_followup_or_ambiguous_exists() {
        let tmp = std::env::temp_dir().join(format!("zora-idle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("zora.sqlite");
        let mut store = Store::open(&db, false).unwrap();
        let sess = "33333333-4444-4555-8666-777777777777";
        store.record_command_with_meta("job-1", "turn 1", "pi", "succeeded", Some(sess), None);
        store.record_command_with_meta("job-2", "turn 2", "pi", "running", Some(sess), None);
        let row1 = store.command_by_id("job-1").unwrap().unwrap();
        assert!(!session_is_idle(&db, &row1));

        store.finish_command("job-2", "succeeded", Some(0), "done");
        assert!(session_is_idle(&db, &row1));

        store.set_status("job-2", "ambiguous");
        assert!(!session_is_idle(&db, &row1));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn prune_trace_logs_only_removes_owned_generated_job_logs() {
        let tmp = std::env::temp_dir().join(format!("zora-prune-{}", uuid::Uuid::new_v4()));
        let traces = tmp.join("traces");
        crate::os::ensure_traces_dir(&traces).unwrap();
        let live_id = "11111111-2222-4333-8444-555555555555";
        let dead_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let dead_desk = "desk-bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
        std::fs::write(traces.join(format!("{live_id}.log")), "live").unwrap();
        std::fs::write(traces.join(format!("{dead_id}.log")), "dead").unwrap();
        std::fs::write(traces.join(format!("{dead_id}.err.log")), "dead err").unwrap();
        std::fs::write(traces.join(format!("{dead_desk}.log")), "dead desk").unwrap();
        std::fs::write(traces.join("debug.log"), "unrelated").unwrap();

        let live = std::collections::HashSet::from([live_id.to_string()]);
        crate::os::prune_trace_logs(&traces, &live);

        assert!(traces.join(format!("{live_id}.log")).exists());
        assert!(!traces.join(format!("{dead_id}.log")).exists());
        assert!(!traces.join(format!("{dead_id}.err.log")).exists());
        assert!(!traces.join(format!("{dead_desk}.log")).exists());
        assert!(traces.join("debug.log").exists());

        // Symlinked directory is never pruned.
        let other = tmp.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(format!("{dead_id}.log")), "keep").unwrap();
        let link = tmp.join("traces-link");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        crate::os::prune_trace_logs(&link, &live);
        assert!(other.join(format!("{dead_id}.log")).exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

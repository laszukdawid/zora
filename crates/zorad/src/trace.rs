//! Live and post-run trace viewer for Zora jobs (`zorad jobs trace <id>`).
//!
//! - For a finished Pi or Claude job in an interactive terminal, opens the agent's own interactive TUI directly
//!   on that session (`pi --session <path>` or `claude --resume <id>` in its workspace) so the user can inspect
//!   the full workflow and optionally continue it.
//! - For an active job (`queued`, `starting`, `running`) — or when `--no-open` / non-TTY / another harness is
//!   used — streams the agent's trace live (Pi/Claude session JSONL when available, plus the guard's per-job
//!   stdout/stderr log) and optionally hands over to the interactive agent TUI once finished.

use crate::{jobs, service, status};
use std::io::{BufRead, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zora_core::config::{Config, PATH_SEPARATOR, expand_tilde, home_dir};
use zora_core::harness::resolve_executable;
use zora_core::store::{CommandRow, Store};

const MAX_TOOL_RESULT_LINES: usize = 30;
const MAX_TOOL_RESULT_CHARS: usize = 2400;
const MAX_TOOL_ARGS_CHARS: usize = 500;
const POLL_INTERVAL: Duration = Duration::from_millis(200);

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
            eprintln!("zorad: cannot read the store at {}: {e}", db.display());
            if wait && is_interactive_tty() {
                wait_for_close();
            }
            return 1;
        }
    };

    let config = load_config_best_effort(config_path);
    let info = resolve_job_context(&row, &config);
    let tty = is_interactive_tty();
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();

    if tty {
        let short: String = row.id.chars().take(8).collect();
        print!("\x1b]2;Zora · {} · {}\x07", row.harness, short);
        let _ = std::io::stdout().flush();
    }

    let active = is_active(&row.status);

    // Finished Pi / Claude jobs in a real terminal open straight into the interactive agent workflow.
    if !active
        && !no_open
        && !follow
        && tty
        && let Some(cmd) = interactive_session_command(&row, &info, &config)
    {
        return exec_interactive(cmd, info.workspace.as_deref(), wait);
    }

    print_header(&row, &info, active || follow, color);

    let mut state = StreamState::new(row.clone(), info.clone(), color);
    let mut current_row = row;
    let mut last_db_check = Instant::now() - Duration::from_secs(1);

    // Initial read of whatever trace exists already.
    state.poll_once();

    if active || follow {
        let mut final_drain = false;
        loop {
            std::thread::sleep(POLL_INTERVAL);
            state.poll_once();
            if last_db_check.elapsed() >= Duration::from_millis(300) {
                last_db_check = Instant::now();
                if let Ok(store) = Store::open(&db, true)
                    && let Ok(Some(updated)) = store.command_by_prefix(&current_row.id)
                {
                    current_row = updated;
                    if !is_active(&current_row.status) {
                        if final_drain {
                            break;
                        }
                        final_drain = true;
                    }
                }
            }
        }
    }

    // For finished jobs with no JSONL output printed yet, also drain raw trace log if anything is there.
    state.drain_raw_fallback();
    print_footer(&current_row, state.printed_any(), color);

    if wait && tty {
        if !no_open && let Some(cmd) = interactive_session_command(&current_row, &info, &config) {
            let label = match info.kind.as_str() {
                "pi" => "Pi",
                "claude" => "Claude",
                _ => &current_row.harness,
            };
            print!(
                "\n{}Press [Enter] to open interactive {} session, or [q] + Enter to close: {}",
                if color { "\x1b[2m" } else { "" },
                label,
                if color { "\x1b[0m" } else { "" }
            );
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).is_ok() {
                let ans = line.trim().to_ascii_lowercase();
                if ans.is_empty() || ans == "o" || ans == "p" || ans == "y" {
                    return exec_interactive(cmd, info.workspace.as_deref(), false);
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
}

fn resolve_job_context(row: &CommandRow, config: &Config) -> JobContext {
    if let Some(h) = config.harnesses.get(&row.harness) {
        let ws = row
            .workspace
            .clone()
            .filter(|w| !w.trim().is_empty())
            .or_else(|| {
                let expanded = expand_tilde(&h.workspace);
                (!expanded.trim().is_empty()).then_some(expanded)
            });
        JobContext {
            kind: h.kind.clone(),
            executable: h.program().to_string(),
            workspace: ws,
        }
    } else {
        let kind = match row.harness.as_str() {
            "pi" | "claude" | "codex" | "agy" => row.harness.clone(),
            _ => "argv".to_string(),
        };
        JobContext {
            kind: kind.clone(),
            executable: row.harness.clone(),
            workspace: row.workspace.clone().filter(|w| !w.trim().is_empty()),
        }
    }
}

fn combined_search_path(config: &Config) -> Vec<String> {
    let mut dirs = config.search_path();
    if let Some(env_path) = std::env::var_os("PATH") {
        for p in env_path.to_string_lossy().split(PATH_SEPARATOR) {
            let p = p.trim();
            if !p.is_empty() && !dirs.iter().any(|d| d == p) {
                dirs.push(p.to_string());
            }
        }
    }
    dirs
}

/// Interactive agent command (`[program, args...]`) for opening a finished session in its native TUI.
fn interactive_session_command(
    row: &CommandRow,
    info: &JobContext,
    config: &Config,
) -> Option<Vec<String>> {
    let session = row.session_id.as_deref().filter(|s| valid_session_id(s))?;
    let search = combined_search_path(config);
    match info.kind.as_str() {
        "pi" => {
            let ws = info.workspace.as_deref()?;
            let session_path = status::pi_session(session, ws)?;
            let exe = resolve_executable(&info.executable, &search)?;
            Some(vec![
                exe,
                "--session".to_string(),
                session_path.to_string_lossy().into_owned(),
            ])
        }
        "claude" => {
            let exe = resolve_executable(&info.executable, &search)?;
            Some(vec![exe, "--resume".to_string(), session.to_string()])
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

/// Claude Code session JSONL path (`~/.claude/projects/<encoded-workspace>/<session>.jsonl`).
pub fn claude_session(session: &str, workspace: &str) -> Option<PathBuf> {
    if !valid_session_id(session) || workspace.trim().is_empty() {
        return None;
    }
    let canonical = std::fs::canonicalize(workspace).ok()?;
    let encoded = canonical.to_string_lossy().replace(['/', '\\'], "-");
    let path = home_dir()?
        .join(".claude/projects")
        .join(encoded)
        .join(format!("{session}.jsonl"));
    path.is_file().then_some(path)
}

fn exec_interactive(argv: Vec<String>, workspace: Option<&str>, wait_on_error: bool) -> i32 {
    let Some((prog, args)) = argv.split_first() else {
        return 1;
    };
    let mut cmd = std::process::Command::new(prog);
    cmd.args(args);
    if let Some(ws) = workspace
        && Path::new(ws).is_dir()
    {
        cmd.current_dir(ws);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("zorad: cannot launch {prog}: {err}");
        if wait_on_error {
            wait_for_close();
        }
        127
    }
    #[cfg(not(unix))]
    {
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
    let short: String = row.id.chars().take(8).collect();
    let (bold, dim, accent, reset) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let status_label = display_status(&row.status, row.summary.as_deref());
    println!(
        "{bold}Zora{reset} {dim}·{reset} {accent}{}{reset} {dim}·{reset} {} {dim}· {}{reset}",
        row.harness, status_label, short
    );
    println!("{dim}Prompt:{reset}    {}", row.text.trim());
    if let Some(ws) = &info.workspace {
        println!("{dim}Workspace:{reset} {ws}");
    }
    if let Some(s) = &row.session_id {
        println!("{dim}Session:{reset}   {s}");
    }
    if live {
        println!(
            "{dim}Watching live trace… (Ctrl+C closes this viewer; the job keeps running){reset}"
        );
    }
    println!("{dim}{}{reset}", "─".repeat(64));
    let _ = std::io::stdout().flush();
}

fn print_footer(row: &CommandRow, printed_any: bool, color: bool) {
    let (green, yellow, red, dim, reset) = if color {
        ("\x1b[32m", "\x1b[33m", "\x1b[31m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    let cancelled = row.status == "failed" && row.summary.as_deref() == Some("cancelled");
    println!("{dim}{}{reset}", "─".repeat(64));
    match row.status.as_str() {
        "succeeded" => println!("{green}✓ Finished (succeeded){reset}"),
        _ if cancelled => println!("{yellow}■ Stopped (cancelled){reset}"),
        "failed" => println!("{red}✗ Failed{reset}"),
        other => println!("{dim}Status: {other}{reset}"),
    }
    if !printed_any {
        if let Some(summary) = row.summary.as_deref()
            && !summary.trim().is_empty()
            && !cancelled
        {
            println!("\n{}", summary.trim());
        } else {
            println!("{dim}(No live trace or session file recorded for this execution.){reset}");
        }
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

struct StreamState {
    row: CommandRow,
    info: JobContext,
    color: bool,
    jsonl_path: Option<PathBuf>,
    jsonl_offset: u64,
    jsonl_partial: String,
    log_path: Option<PathBuf>,
    log_offset: u64,
    printed_jsonl: bool,
    printed_log: bool,
}

impl StreamState {
    fn new(row: CommandRow, info: JobContext, color: bool) -> Self {
        let log_path = jobs::trace_file(&row.id);
        Self {
            row,
            info,
            color,
            jsonl_path: None,
            jsonl_offset: 0,
            jsonl_partial: String::new(),
            log_path,
            log_offset: 0,
            printed_jsonl: false,
            printed_log: false,
        }
    }

    fn printed_any(&self) -> bool {
        self.printed_jsonl || self.printed_log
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
            "pi" => status::pi_session(session, ws),
            "claude" => claude_session(session, ws),
            _ => None,
        };
    }

    fn poll_once(&mut self) {
        self.resolve_jsonl();
        if self.jsonl_path.is_some() {
            self.poll_jsonl();
        } else {
            self.poll_raw_log();
        }
    }

    fn drain_raw_fallback(&mut self) {
        if !self.printed_jsonl {
            self.poll_raw_log();
        }
    }

    fn poll_jsonl(&mut self) {
        let Some(path) = self.jsonl_path.clone() else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return;
        };
        if !meta.is_file() || meta.len() <= self.jsonl_offset {
            return;
        }
        let Ok(mut f) = std::fs::File::open(&path) else {
            return;
        };
        if f.seek(SeekFrom::Start(self.jsonl_offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return;
        }
        self.jsonl_offset += buf.len() as u64;
        self.jsonl_partial.push_str(&String::from_utf8_lossy(&buf));

        let mut drained = 0usize;
        let text = self.jsonl_partial.clone();
        for segment in text.split_inclusive('\n') {
            if !segment.ends_with('\n') {
                break;
            }
            drained += segment.len();
            let line = segment.trim();
            if line.is_empty() {
                continue;
            }
            let rendered = match self.info.kind.as_str() {
                "pi" => render_pi_line(line, self.color),
                "claude" => render_claude_line(line, self.color),
                _ => None,
            };
            if let Some(out) = rendered {
                println!("{out}");
                self.printed_jsonl = true;
            }
        }
        if drained > 0 {
            self.jsonl_partial.drain(..drained);
            let _ = std::io::stdout().flush();
        }
    }

    fn poll_raw_log(&mut self) {
        let Some(path) = self.log_path.clone() else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return;
        };
        if !meta.is_file() || meta.len() <= self.log_offset {
            return;
        }
        let Ok(mut f) = std::fs::File::open(&path) else {
            return;
        };
        if f.seek(SeekFrom::Start(self.log_offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return;
        }
        self.log_offset += buf.len() as u64;
        let text = String::from_utf8_lossy(&buf);
        print!("{text}");
        let _ = std::io::stdout().flush();
        self.printed_log = true;
    }
}

/// Renders one Pi session JSONL line into human-readable terminal text, or `None` for non-display metadata.
pub fn render_pi_line(line: &str, color: bool) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let (bold, dim, cyan, green, red, reset) = if color {
        (
            "\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };

    match v["type"].as_str()? {
        "model_change" => {
            let provider = v["provider"].as_str().unwrap_or("");
            let model = v["modelId"].as_str().unwrap_or("");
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
                    let text = extract_text_blocks(&msg["content"]);
                    (!text.is_empty()).then(|| format!("\n{bold}❯ {text}{reset}"))
                }
                "assistant" => {
                    let mut parts = Vec::new();
                    if let Some(items) = msg["content"].as_array() {
                        for item in items {
                            match item["type"].as_str().unwrap_or("") {
                                "thinking" => {
                                    let t = item["thinking"].as_str().unwrap_or("").trim();
                                    if !t.is_empty() {
                                        parts.push(format!(
                                            "{dim}[thinking] {}{reset}",
                                            indent_multiline(t, "  ")
                                        ));
                                    }
                                }
                                "toolCall" => {
                                    let name = item["name"].as_str().unwrap_or("tool");
                                    let summary = format_tool_call(name, &item["arguments"]);
                                    parts.push(format!("{cyan}{bold}▸ {summary}{reset}"));
                                }
                                "text" => {
                                    let t = item["text"].as_str().unwrap_or("").trim();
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
                        parts.push(format!("{red}✗ {err}{reset}"));
                    }
                    (!parts.is_empty()).then(|| parts.join("\n"))
                }
                "toolResult" => {
                    let tool = msg["toolName"].as_str().unwrap_or("tool");
                    let is_err = msg["isError"].as_bool().unwrap_or(false);
                    let raw = extract_text_blocks(&msg["content"]);
                    if raw.is_empty() && !is_err {
                        return None;
                    }
                    let clipped = clip_tool_output(&raw);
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
pub fn render_claude_line(line: &str, color: bool) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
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
                            let t = item["thinking"].as_str().unwrap_or("").trim();
                            if !t.is_empty() {
                                parts.push(format!(
                                    "{dim}[thinking] {}{reset}",
                                    indent_multiline(t, "  ")
                                ));
                            }
                        }
                        "tool_use" => {
                            let name = item["name"].as_str().unwrap_or("tool");
                            let summary = format_tool_call(name, &item["input"]);
                            parts.push(format!("{cyan}{bold}▸ {summary}{reset}"));
                        }
                        "text" => {
                            let t = item["text"].as_str().unwrap_or("").trim();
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
                        let clipped = clip_tool_output(&raw);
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
            let text = extract_text_blocks(&msg["content"]);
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
}

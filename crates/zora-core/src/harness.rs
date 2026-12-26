//! Builds harness argv (no shell; `{prompt}` is one argument) and summarizes results.

use crate::config::{Config, Harness, expand_tilde};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessSpec {
    pub id: String,
    /// The harness type: claude, codex, pi, agy or argv.
    pub kind: String,
    pub workspace: String,
    pub executable: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub answer: Answer,
    pub dry_run: bool,
    /// The command line before Zora's per-turn flags (system prompt, session, answer mode).
    pub base: Vec<String>,
    /// System-prompt paragraphs every turn gets (the tools, the spoken-reply hint).
    pub system: Vec<String>,
}

/// Appended for "…, answer me" turns.
pub const ANSWER_PROMPT: &str = "The person asked this out loud and ended with \"answer me\": they want a reply, \
     not an action. Don't change anything; only look things up.";

/// Appended when Zora speaks the reply.
pub const SPOKEN_PROMPT: &str = "Your final reply is read aloud to the person. Keep it to one to three short plain \
     sentences: no markdown, no lists, no file paths unless they ask for one.";

/// The talk agent's instructions: it answers, proposes and never acts.
pub const TALK_PROMPT: &str = "You are Zora, the voice of the person's Mac. You talk with them while other agents \
     (Claude, Pi, Codex, Antigravity) work in the background. You have no tools: you can't look anything up, open anything, or \
     start or stop work. Answer from what Zora gives you: what's on screen, the jobs, and the conversation so far. \
     Your reply is read aloud: one to three short plain sentences, no markdown, no lists. If what you were given \
     doesn't hold the answer, say what's missing and suggest asking an agent. When the person wants something done, \
     say what you would hand over (for a message, its exact wording) and never say it's done: they hand it over \
     themselves by saying \"do it\".";

/// Pi with nothing but the model: no tools, MCP, session, extensions, skills or project files.
const PI_TALK_FLAGS: [&str; 9] = [
    "--no-tools",
    "--no-mcp",
    "--no-session",
    "--no-extensions",
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
    "--offline",
    "-p",
];

/// How the harness's output becomes the job summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Claude Code: a result object or event list if it printed one, else the whole stdout.
    Claude,
    /// The whole stdout is the agent's final answer (`codex exec`, `pi -p`).
    Stdout,
    /// Unknown output: the last non-empty line.
    LastLine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessResult {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub summary: String,
}

/// Pi's model, provider and thinking level from a worker's `extraArgs`, and nothing else: an explicit `--tools` or
/// extension there would give the talk agent tools again.
fn model_settings(extra: &[String]) -> Vec<String> {
    const TAKES_VALUE: [&str; 3] = ["--model", "--provider", "--thinking"];
    let mut out = Vec::new();
    let mut it = extra.iter();
    while let Some(a) = it.next() {
        if TAKES_VALUE.contains(&a.as_str()) {
            if let Some(v) = it.next() {
                out.extend([a.clone(), v.clone()]);
            }
        } else if let Some((flag, value)) = a.split_once('=')
            && TAKES_VALUE.contains(&flag)
            && !value.is_empty()
        {
            // Pi doesn't read `--model=x`: it gets two words.
            out.extend([flag.to_string(), value.to_string()]);
        }
    }
    out
}

impl HarnessSpec {
    pub fn from_config(id: &str, h: &Harness, config: &Config) -> HarnessSpec {
        let with_prompt = |head: &[&str], tail: &[&str]| -> Vec<String> {
            let mut a: Vec<String> = head.iter().map(|s| s.to_string()).collect();
            a.extend(h.extra_args.iter().cloned());
            a.extend(tail.iter().map(|s| s.to_string()));
            a
        };
        let (args, answer) = match h.kind.as_str() {
            "claude" => {
                // Plain text: Claude prints only its final answer. (The JSON format is a long event list whose
                // shape changes between versions and can exceed the captured output.)
                let mut a: Vec<String> = ["-p", "{prompt}", "--output-format", "text"]
                    .map(String::from)
                    .to_vec();
                if let Some(mode) = &h.permission_mode {
                    a.extend(["--permission-mode".to_string(), mode.clone()]);
                }
                if !h.allowed_tools.is_empty() {
                    a.push("--allowedTools".into());
                    a.extend(h.allowed_tools.iter().cloned());
                }
                a.extend(h.extra_args.iter().cloned());
                (a, Answer::Claude)
            }
            // `exec` prints progress on stderr and only the final message on stdout. The default sandbox is
            // read-only; workspace-write lets it edit the project, like Claude's acceptEdits. `--` keeps a
            // one-word prompt such as "review" from running a subcommand.
            "codex" => (
                with_prompt(
                    &["exec", "--sandbox", "workspace-write"],
                    &["--", "{prompt}"],
                ),
                Answer::Stdout,
            ),
            // Pi rejects `--`; after `-p` the next word is always the prompt, never a subcommand.
            "pi" => (with_prompt(&["-p"], &["{prompt}"]), Answer::Stdout),
            // Antigravity (`agy`): `-p` takes the prompt as its argument, so keep it last after extraArgs.
            "agy" => (
                with_prompt(&["--output-format", "text"], &["-p", "{prompt}"]),
                Answer::Stdout,
            ),
            _ => (h.args.clone(), Answer::LastLine),
        };
        let mut env: Vec<(String, String)> =
            h.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut system = Vec::new();
        if config.capabilities.any() {
            // The tools are subcommands of this binary; a custom harness reads ZORA_TOOLS itself.
            let zorad = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "zorad".into());
            let tools = config.capabilities.instructions(&zorad);
            env.push(("ZORA_BIN".into(), zorad));
            env.push(("ZORA_TOOLS".into(), tools.clone()));
            system.push(tools);
        }
        if config.speak_replies {
            env.push(("ZORA_SPEAKS".into(), "1".into()));
            system.push(SPOKEN_PROMPT.into());
        }
        let mut spec = HarnessSpec {
            id: id.to_string(),
            kind: h.kind.clone(),
            workspace: expand_tilde(&h.workspace),
            executable: h.program().to_string(),
            args: vec![],
            env,
            answer,
            dry_run: config.dry_run,
            base: args,
            system,
        };
        spec.args = spec.turn_args(false, None, false);
        spec
    }

    /// The talk agent: harness `h` with no tools, run in `workspace` (an empty folder of Zora's). A `pi` harness gets
    /// its model settings and nothing else; an `argv` one runs as configured, with `ZORA_TALK=1`.
    pub fn talk(id: &str, h: &Harness, config: &Config, workspace: &str) -> HarnessSpec {
        let (args, env) = match h.kind.as_str() {
            "pi" => {
                let mut a: Vec<String> = vec!["--append-system-prompt".into(), TALK_PROMPT.into()];
                a.extend(PI_TALK_FLAGS.map(String::from));
                a.extend(model_settings(&h.extra_args));
                a.push("{prompt}".into());
                (a, vec![])
            }
            _ => (
                h.args.clone(),
                vec![
                    ("ZORA_TALK".to_string(), "1".to_string()),
                    ("ZORA_TALK_PROMPT".to_string(), TALK_PROMPT.to_string()),
                ],
            ),
        };
        let mut env: Vec<(String, String)> = h
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .chain(env)
            .collect();
        env.push(("ZORA_SPEAKS".into(), "1".into()));
        HarnessSpec {
            id: id.to_string(),
            kind: h.kind.clone(),
            workspace: workspace.to_string(),
            executable: h.program().to_string(),
            args: args.clone(),
            env,
            answer: Answer::Stdout,
            dry_run: config.dry_run,
            base: args,
            system: vec![],
        }
    }

    /// The desktop helper of `desktopLane.command`, run in `workspace` with the tools' environment.
    pub fn desktop(config: &Config, workspace: &str) -> Option<HarnessSpec> {
        let (program, args) = config.desktop_lane.command.split_first()?;
        let helper = Harness {
            kind: "argv".into(),
            workspace: workspace.into(),
            executable: program.clone(),
            args: args.to_vec(),
            ..Harness::default()
        };
        let mut spec = HarnessSpec::from_config("desktop", &helper, config);
        spec.workspace = workspace.to_string();
        Some(spec)
    }

    /// The spec for one turn: an "answer me" turn is read-only, and `session` names the conversation, `resume`
    /// meaning it already has turns. The harness also gets them as ZORA_ANSWER, ZORA_SESSION and ZORA_FOLLOW_UP.
    pub fn for_turn(&self, answer: bool, session: &str, resume: bool) -> HarnessSpec {
        let mut s = self.clone();
        s.args = self.turn_args(answer, Some(session), resume);
        s.env.push(("ZORA_SESSION".into(), session.into()));
        if resume {
            s.env.push(("ZORA_FOLLOW_UP".into(), "1".into()));
        }
        if answer {
            s.env.push(("ZORA_ANSWER".into(), "1".into()));
        }
        s
    }

    fn turn_args(&self, answer: bool, session: Option<&str>, resume: bool) -> Vec<String> {
        let mut base = self.base.clone();
        let mut pre: Vec<String> = Vec::new();
        let mut system = self.system.clone();
        if answer {
            system.push(ANSWER_PROMPT.into());
        }
        match self.kind.as_str() {
            "claude" => {
                if answer {
                    // Plan mode reads but doesn't edit or run anything.
                    if let Some(i) = base.iter().position(|a| a == "--permission-mode") {
                        base.drain(i..(i + 2).min(base.len()));
                    }
                    pre.extend(["--permission-mode".into(), "plan".into()]);
                }
                if let Some(id) = session {
                    let flag = if resume { "--resume" } else { "--session-id" };
                    pre.extend([flag.to_string(), id.to_string()]);
                }
            }
            "pi" => {
                if answer {
                    // `--tools` keeps MCP tools, which can write (send, edit): none in an answer turn.
                    pre.extend(["--tools".into(), "read".into(), "--no-mcp".into()]);
                }
                if let Some(id) = session {
                    // Creates the session the first time, continues it after.
                    pre.extend(["--session-id".into(), id.to_string()]);
                }
            }
            "codex" => {
                if answer && let Some(a) = base.iter_mut().find(|a| *a == "workspace-write") {
                    *a = "read-only".into();
                }
            }
            "agy" if answer => {
                // Plan mode reads without editing or running mutating actions.
                let mut i = 0;
                while i < base.len() {
                    if base[i] == "--mode" {
                        base.drain(i..(i + 2).min(base.len()));
                    } else if base[i].starts_with("--mode=") {
                        base.remove(i);
                    } else {
                        i += 1;
                    }
                }
                pre.extend(["--mode".into(), "plan".into()]);
            }
            _ => {}
        }
        // Before the rest: Pi takes the word after `-p` as the prompt.
        if matches!(self.kind.as_str(), "claude" | "pi") && !system.is_empty() {
            pre.splice(
                0..0,
                ["--append-system-prompt".to_string(), system.join("\n\n")],
            );
        }
        pre.extend(base);
        pre
    }

    /// The prompt with Zora's context block in front, for the agents Zora knows; any harness also gets it as
    /// ZORA_CONTEXT.
    pub fn with_context(&mut self, prompt: &str, context: Option<&str>) -> String {
        let Some(context) = context else {
            return prompt.to_string();
        };
        self.env.push(("ZORA_CONTEXT".into(), context.into()));
        if matches!(self.kind.as_str(), "claude" | "pi" | "codex" | "agy") {
            format!("{context}\nThe command:\n{prompt}")
        } else {
            prompt.to_string()
        }
    }

    pub fn argv(&self, prompt: &str) -> Vec<String> {
        self.args
            .iter()
            .map(|a| {
                if a == "{prompt}" {
                    prompt.to_string()
                } else {
                    a.clone()
                }
            })
            .collect()
    }

    pub fn summarize(&self, exit_code: i32, stdout: &str, stderr: &str) -> HarnessResult {
        if self.answer == Answer::Claude {
            // Claude Code prints either one result object or (newer versions) an array of events whose last
            // `"type": "result"` element carries the answer.
            #[derive(serde::Deserialize)]
            struct Out {
                #[serde(rename = "type")]
                kind: Option<String>,
                result: Option<String>,
                is_error: Option<bool>,
            }
            let trimmed = stdout.trim();
            let out = serde_json::from_str::<Out>(trimmed)
                .ok()
                .or_else(|| {
                    serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
                        .ok()?
                        .into_iter()
                        .rev()
                        .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("result"))
                        .and_then(|e| serde_json::from_value::<Out>(e).ok())
                })
                .or_else(|| last_result_object(trimmed));
            if let Some(out) = out.filter(|o| o.kind.as_deref().is_none_or(|k| k == "result")) {
                let ok = exit_code == 0 && out.is_error != Some(true);
                let text = out.result.unwrap_or_default().trim().to_string();
                let summary = if text.is_empty() {
                    if ok { "done" } else { "failed" }.to_string()
                } else {
                    text
                };
                return HarnessResult {
                    success: ok,
                    exit_code: Some(exit_code),
                    summary,
                };
            }
        }
        if self.answer != Answer::LastLine {
            // Plain-text answer: the whole reply is the summary; the exit code says whether it worked.
            let text = stdout.trim();
            if !text.is_empty() {
                return HarnessResult {
                    success: exit_code == 0,
                    exit_code: Some(exit_code),
                    summary: if exit_code == 0 {
                        text.to_string()
                    } else {
                        format!("exit {exit_code}: {text}")
                    },
                };
            }
        }
        last_line_summary(exit_code, stdout, stderr)
    }
}

/// Output may be truncated at the front (only the tail is kept), so the array is not valid JSON as a whole:
/// parse the object that starts at the last `{"type":"result"` marker.
fn last_result_object<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    let at = text.rfind("{\"type\":\"result\"")?;
    serde_json::Deserializer::from_str(&text[at..])
        .into_iter::<T>()
        .next()?
        .ok()
}

pub fn last_line_summary(exit_code: i32, stdout: &str, stderr: &str) -> HarnessResult {
    let source = if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    let line = source
        .lines()
        .rfind(|l| !l.is_empty())
        .unwrap_or("no output")
        .to_string();
    HarnessResult {
        success: exit_code == 0,
        exit_code: Some(exit_code),
        summary: if exit_code == 0 {
            line
        } else {
            format!("exit {exit_code}: {line}")
        },
    }
}

/// The command line that starts `executable`: the resolved program, or on Windows what an npm shim starts.
pub fn resolve_command(executable: &str, search_path: &[String]) -> Result<Vec<String>, String> {
    let exe = resolve_executable(executable, search_path)
        .ok_or_else(|| format!("{executable} not found on PATH"))?;
    #[cfg(windows)]
    {
        let lower = exe.to_ascii_lowercase();
        if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            return windows_shim(&exe, search_path);
        }
    }
    Ok(vec![exe])
}

/// Resolves a bare executable name against the configured search path.
#[cfg(unix)]
pub fn resolve_executable(executable: &str, search_path: &[String]) -> Option<String> {
    let expanded = expand_tilde(executable);
    let is_exec = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        p.is_file()
            && p.metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    };
    if expanded.contains('/') {
        return is_exec(Path::new(&expanded)).then_some(expanded);
    }
    search_path
        .iter()
        .map(|d| Path::new(d).join(&expanded))
        .find(|p| is_exec(p))
        .map(|p| p.to_string_lossy().into_owned())
}

/// Like Unix, plus the `PATHEXT` suffixes when the name has none of them.
#[cfg(windows)]
pub fn resolve_executable(executable: &str, search_path: &[String]) -> Option<String> {
    let expanded = expand_tilde(executable);
    let candidates = |base: &Path| -> Vec<std::path::PathBuf> {
        let has_ext = base.extension().is_some_and(|e| {
            ["exe", "com", "cmd", "bat"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        });
        if has_ext {
            return vec![base.to_path_buf()];
        }
        [".exe", ".com", ".cmd", ".bat"]
            .iter()
            .map(|x| std::path::PathBuf::from(format!("{}{x}", base.display())))
            .collect()
    };
    if expanded.contains(['/', '\\', ':']) {
        return candidates(Path::new(&expanded))
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned());
    }
    search_path
        .iter()
        .flat_map(|d| candidates(&Path::new(d).join(&expanded)))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// cmd.exe parses a batch file's arguments again, so a batch file never receives the prompt. An npm shim
/// (`claude.cmd`) is replaced by what it starts; any other batch file is refused.
#[cfg(windows)]
fn windows_shim(shim: &str, search_path: &[String]) -> Result<Vec<String>, String> {
    let refuse = || {
        format!(
            "{shim} is a batch file, which cannot receive the prompt safely; point the harness at a .exe \
             (for Claude Code, the native installer's claude.exe)"
        )
    };
    let text = std::fs::read(shim).map_err(|_| refuse())?;
    let target = npm_shim_target(&String::from_utf8_lossy(&text)).ok_or_else(refuse)?;
    let dir = Path::new(shim).parent().unwrap_or(Path::new("."));
    let path = |t: &str| {
        let p = dir.join(t);
        p.is_file()
            .then(|| p.to_string_lossy().into_owned())
            .ok_or_else(refuse)
    };
    match target {
        NpmShim::Program(t) => Ok(vec![path(&t)?]),
        NpmShim::Node(t) => {
            // The shim's own rule: node.exe beside it, else node from the path.
            let node = dir.join("node.exe");
            let node = if node.is_file() {
                node.to_string_lossy().into_owned()
            } else {
                resolve_executable("node.exe", search_path)
                    .ok_or_else(|| format!("node not found on PATH (needed by {shim})"))?
            };
            Ok(vec![node, path(&t)?])
        }
    }
}

/// What an npm shim starts; the path is relative to the shim's folder.
#[derive(Debug, PartialEq, Eq)]
pub enum NpmShim {
    /// `node <script>`: a `#!/usr/bin/env node` script, with no interpreter arguments or variables.
    Node(String),
    /// A program run directly (a target without a shebang); only `.exe` is accepted.
    Program(String),
}

const SHIM_HEAD: [&str; 8] = [
    "@ECHO off",
    "GOTO start",
    ":find_dp0",
    "SET dp0=%~dp0",
    "EXIT /b",
    ":start",
    "SETLOCAL",
    "CALL :find_dp0",
];
const SHIM_LAUNCH: &str = "endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & ";

/// Recognizes exactly the `.cmd` files npm's `cmd-shim` (6 to 8, and its current main) writes for a node script or
/// a program, and returns the target of the invocation line. Anything else (interpreter flags, `@SET` variables,
/// another interpreter, edits) is `None`.
pub fn npm_shim_target(cmd_text: &str) -> Option<NpmShim> {
    let lines: Vec<&str> = cmd_text.lines().collect();
    let rest = lines.strip_prefix(&SHIM_HEAD[..])?;
    let target = |s: &str| {
        let t = s.strip_prefix("\"%dp0%\\")?.strip_suffix('"')?;
        (!t.is_empty() && !t.contains(['"', '%', '\r', '\n'])).then(|| t.to_string())
    };
    match rest {
        [line] => {
            let t = target(line.strip_suffix("   %*")?)?;
            t.to_ascii_lowercase()
                .ends_with(".exe")
                .then_some(NpmShim::Program(t))
        }
        ["", if_exists, local, or_else, path_node, tail @ ..] => {
            let node_block = *if_exists == "IF EXIST \"%dp0%\\node.exe\" ("
                && *local == "  SET \"_prog=%dp0%\\node.exe\""
                && *or_else == ") ELSE ("
                && *path_node == "  SET \"_prog=node\"";
            if !node_block {
                return None;
            }
            let call = match tail {
                ["  SET PATHEXT=%PATHEXT:;.JS;=;%", ")", "", last] => last
                    .strip_prefix(SHIM_LAUNCH)?
                    .strip_prefix("\"%_prog%\"  ")?,
                [")", "", last] => last
                    .strip_prefix(SHIM_LAUNCH)?
                    .strip_prefix("set PATHEXT=%PATHEXT:;.JS;=;% & \"%_prog%\"  ")?,
                _ => return None,
            };
            Some(NpmShim::Node(target(call.strip_suffix(" %*")?)?))
        }
        _ => None,
    }
}

/// What Zora says for a finished job: the reply as plain speech (no markdown, links, paths or code), cut at a sentence
/// near 400 characters; or a short failure. None for nothing to say.
pub fn spoken(summary: &str, success: bool) -> Option<String> {
    if !success && summary == "cancelled" {
        return Some("Stopped.".into());
    }
    let mut s = String::new();
    let mut rest = summary;
    // [text](url) → text
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        match (after.find("]("), after.find(']')) {
            (Some(close), Some(first)) if close == first => {
                let tail = &after[close + 2..];
                if let Some(end) = tail.find(')') {
                    s.push_str(&rest[..open]);
                    s.push_str(&after[..close]);
                    rest = &tail[end + 1..];
                    continue;
                }
                break;
            }
            _ => {
                s.push_str(&rest[..open + 1]);
                rest = after;
            }
        }
    }
    s.push_str(rest);
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| {
            let w = w.trim_start_matches(['(', '"', '\'']);
            !(w.starts_with("http://")
                || w.starts_with("https://")
                || w.starts_with('/')
                || w.starts_with("~/"))
        })
        .collect();
    let mut text: String = words
        .join(" ")
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '#' | '|' | '_' | '>'))
        .collect();
    text = text.trim().to_string();
    if text.is_empty() {
        return (!success).then(|| "That failed.".into());
    }
    let limit = if success { 400 } else { 200 };
    if text.chars().count() > limit {
        let cut: String = text.chars().take(limit).collect();
        text = match cut.rfind(['.', '!', '?']) {
            Some(i) if i > limit / 3 => cut[..=i].to_string(),
            _ => format!("{}…", cut.trim_end()),
        };
    }
    Some(if success {
        text
    } else {
        format!("That failed: {text}")
    })
}

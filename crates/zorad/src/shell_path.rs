//! The `PATH` a terminal has, so an agent installed under nvm, bun, cargo or similar is found without a `path`
//! setting. Zora.app and launchd start zorad with only the system folders.

use std::time::Duration;

const MARKER: &str = "__ZORA_PATH__=";

/// The folders on the user's login shell `PATH`, then on this process's `PATH`.
pub async fn user_path() -> Vec<String> {
    let mut dirs = login_shell_path().await.unwrap_or_else(|e| {
        eprintln!("[zorad] cannot read the login shell's PATH: {e}");
        Vec::new()
    });
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p).map(|d| d.to_string_lossy().into_owned()));
    }
    dirs
}

/// `configured` first, then the folders of `extra` it lacks.
pub fn merge(configured: &[String], extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in configured.iter().chain(extra) {
        if !d.is_empty() && !out.contains(d) {
            out.push(d.clone());
        }
    }
    out
}

#[cfg(unix)]
async fn login_shell_path() -> Result<Vec<String>, String> {
    use tokio::process::Command;
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/'))
        .unwrap_or_else(|| {
            let zsh = std::path::Path::new("/bin/zsh").exists();
            if zsh { "/bin/zsh" } else { "/bin/sh" }.into()
        });
    let mut cmd = Command::new(&shell);
    // Interactive too: nvm and most version managers are set up in .zshrc or .bashrc.
    cmd.args(["-ilc", &format!("printf '\\n{MARKER}%s\\n' \"$PATH\"")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    // SAFETY: setsid is async-signal-safe. A new session has no controlling terminal, so the shell cannot stop
    // on, or read from, the terminal zorad was started in.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| format!("{shell} took over 10 s"))?
        .map_err(|e| format!("cannot run {shell}: {e}"))?;
    parse(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| format!("{shell} printed no PATH"))
}

#[cfg(windows)]
async fn login_shell_path() -> Result<Vec<String>, String> {
    // A Windows process already inherits the user's PATH.
    Ok(Vec::new())
}

/// The folders after the last marker; rc files may print before it.
fn parse(stdout: &str) -> Option<Vec<String>> {
    let line = stdout.lines().rev().find_map(|l| l.strip_prefix(MARKER))?;
    Some(
        line.split(':')
            .filter(|d| d.starts_with('/'))
            .map(String::from)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_takes_the_last_marker_and_keeps_absolute_folders() {
        let out = "welcome\n__ZORA_PATH__=/old\nmotd\n__ZORA_PATH__=/a/bin::rel:/usr/bin\n";
        assert_eq!(parse(out), Some(vec!["/a/bin".into(), "/usr/bin".into()]));
        assert_eq!(parse("no marker\n"), None);
    }

    #[test]
    fn merge_keeps_configured_order_and_drops_repeats() {
        let c = vec!["/opt/homebrew/bin".to_string(), "/usr/bin".into()];
        let e = vec!["/nvm/bin".to_string(), "/usr/bin".into(), "/nvm/bin".into()];
        assert_eq!(merge(&c, &e), ["/opt/homebrew/bin", "/usr/bin", "/nvm/bin"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn login_shell_path_reads_the_shells_path() {
        let dirs = login_shell_path().await.expect("login shell PATH");
        assert!(dirs.iter().any(|d| d == "/usr/bin"), "{dirs:?}");
    }
}

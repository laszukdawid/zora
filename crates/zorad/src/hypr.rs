//! Hyprland's request socket: the windows on screen and the focused monitor.

use serde_json::Value;
#[cfg(target_os = "linux")]
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    sync::mpsc,
    time::Duration,
};

/// The answer to one JSON request (`clients`, `monitors`); None outside a Hyprland session.
#[cfg(target_os = "linux")]
fn ask(what: &str) -> Option<Value> {
    let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?)
        .join("hypr")
        .join(std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?)
        .join(".socket.sock");
    let request = format!("j/{what}");
    // Asked from the service loop: a stuck compositor must not hold it up. The thread bounds the whole exchange,
    // since connecting has no timeout and the socket's own apply to each read.
    let limit = Duration::from_millis(300);
    // One at a time, so threads don't pile up behind a stuck compositor.
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let answer = exchange(path, &request, limit);
        BUSY.store(false, Ordering::Release);
        let _ = tx.send(answer);
    });
    rx.recv_timeout(limit).ok()?
}

#[cfg(target_os = "linux")]
fn exchange(path: PathBuf, request: &str, limit: Duration) -> Option<Value> {
    let mut s = UnixStream::connect(path).ok()?;
    s.set_read_timeout(Some(limit)).ok()?;
    s.set_write_timeout(Some(limit)).ok()?;
    s.write_all(request.as_bytes()).ok()?;
    let mut out = Vec::new();
    s.take(4 << 20).read_to_end(&mut out).ok()?;
    serde_json::from_slice(&out).ok()
}

/// (app, title) of each window on a visible workspace, most recently focused first.
#[cfg(target_os = "linux")]
pub fn windows() -> Vec<(String, String)> {
    match (ask("clients"), ask("monitors")) {
        (Some(clients), Some(monitors)) => visible(&clients, &monitors),
        _ => vec![],
    }
}

/// The connector name of the focused monitor ("DP-1").
#[cfg(target_os = "linux")]
pub fn focused_monitor() -> Option<String> {
    let monitors = ask("monitors")?;
    let m = monitors.as_array()?.iter().find(|m| m["focused"] == true)?;
    Some(m["name"].as_str()?.to_string())
}

fn visible(clients: &Value, monitors: &Value) -> Vec<(String, String)> {
    // Id 0 stands for "no special workspace open".
    let shown: Vec<i64> = monitors
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| [&m["activeWorkspace"]["id"], &m["specialWorkspace"]["id"]])
        .filter_map(Value::as_i64)
        .filter(|id| *id != 0)
        .collect();
    let mut windows: Vec<&Value> = clients
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["mapped"] != false && c["hidden"] != true)
        .filter(|c| {
            c["workspace"]["id"]
                .as_i64()
                .is_some_and(|id| shown.contains(&id))
        })
        .collect();
    // -1 is a window that never had focus.
    windows.sort_by_key(|c| {
        c["focusHistoryID"]
            .as_i64()
            .filter(|id| *id >= 0)
            .unwrap_or(i64::MAX)
    });
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    windows
        .into_iter()
        .map(|c| (text(&c["class"]), text(&c["title"])))
        .filter(|(app, _)| !app.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_windows_on_visible_workspaces_latest_focus_first() {
        let monitors = json!([
            {"name": "DP-1", "focused": true, "activeWorkspace": {"id": 2}, "specialWorkspace": {"id": 0}},
            {"name": "eDP-1", "focused": false, "activeWorkspace": {"id": 5}, "specialWorkspace": {"id": -98}},
        ]);
        let window = |class: &str, ws: i64, focus: i64, hidden: bool| {
            json!({"class": class, "title": format!("{class} title"), "mapped": true, "hidden": hidden,
                   "workspace": {"id": ws}, "focusHistoryID": focus})
        };
        let mut unmapped = window("unmapped", 2, 5, false);
        unmapped["mapped"] = json!(false);
        let clients = json!([
            unmapped,
            window("no-workspace", 0, 6, false),
            window("never-focused", 2, -1, false),
            window("firefox", 5, 3, false),
            window("foot", 2, 0, false),
            window("elsewhere", 1, 1, false),
            window("grouped", 2, 2, true),
            window("scratch", -98, 4, false),
        ]);
        let want = ["foot", "firefox", "scratch", "never-focused"]
            .map(|a| (a.to_string(), format!("{a} title")));
        assert_eq!(visible(&clients, &monitors), want);
        assert!(visible(&Value::Null, &Value::Null).is_empty());
    }
}

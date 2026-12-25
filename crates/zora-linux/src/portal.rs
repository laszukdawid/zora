//! Screenshots and screen casts through the desktop portal (xdg-desktop-portal), which GNOME (Ubuntu, Fedora), KDE
//! Plasma and others provide. The desktop asks the person, the first time or each time, as it sees fit.

use futures_util::StreamExt;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zbus::zvariant::{DynamicType, OwnedFd, OwnedObjectPath, OwnedValue, Value};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";

/// How long the person has to answer. The core waits 60 s for this program (docs/protocol.md), and a recorder needs
/// some of that to start.
const PATIENCE: Duration = Duration::from_secs(45);

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

/// Whether this session has a portal. It isn't started for the answer: at login it may not be ready yet.
pub fn available() -> bool {
    let session = ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()));
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    session
        && dirs
            .split(':')
            .chain(["/usr/local/share", "/usr/share"])
            .any(|d| {
                Path::new(d)
                    .join("dbus-1/services/org.freedesktop.portal.Desktop.service")
                    .exists()
            })
}

async fn connect() -> Result<zbus::Connection, String> {
    zbus::Connection::session()
        .await
        .map_err(|e| format!("no D-Bus session bus: {e}"))
}

/// The options every request takes, with the name its answer comes under.
fn options<'a, const N: usize>(token: &'a str, more: [(&'a str, Value<'a>); N]) -> Options<'a> {
    let mut o = Options::from(more);
    o.insert("handle_token", token.into());
    o
}

/// Calls a portal method and waits for its `Response`, which comes once the person has answered. `body` has the
/// `options` made with `token`.
async fn request<B>(
    conn: &zbus::Connection,
    interface: &str,
    method: &str,
    token: &str,
    body: &B,
) -> Result<Results, String>
where
    B: serde::Serialize + DynamicType,
{
    let failed = |e: String| format!("the desktop portal ({method}): {e}");
    // Known in advance, so the answer can't come before anyone listens.
    let sender = conn.unique_name().map(|n| n.as_str()).unwrap_or_default();
    let handle = format!(
        "{PATH}/request/{}/{token}",
        sender.trim_start_matches(':').replace('.', "_")
    );
    let answer = zbus::Proxy::new(conn, SERVICE, handle, "org.freedesktop.portal.Request")
        .await
        .map_err(|e| failed(e.to_string()))?;
    let mut answers = answer
        .receive_signal("Response")
        .await
        .map_err(|e| failed(e.to_string()))?;
    conn.call_method(Some(SERVICE), PATH, Some(interface), method, body)
        .await
        .map_err(|e| failed(e.to_string()))?;
    let next = tokio::select! {
        next = answers.next() => next,
        why = unanswered() => {
            // Takes the question off the screen; leaving without that crashes GNOME's portal.
            let _ = answer.call_method("Close", &()).await;
            return Err(why.into());
        }
    };
    let answer = next.ok_or_else(|| failed("the session bus went away".into()))?;
    match answer.body().deserialize::<(u32, Results)>() {
        Ok((0, results)) => Ok(results),
        Ok((1, _)) => Err("the desktop asked, and the answer was no".into()),
        Ok(_) => Err(failed("this desktop can't do it, or refused".into())),
        Err(e) => Err(failed(e.to_string())),
    }
}

/// Ends when it's no use waiting for the person any longer.
async fn unanswered() -> &'static str {
    let end = tokio::time::Instant::now() + PATIENCE;
    while tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut stdout = libc::pollfd {
            fd: 1,
            events: 0,
            revents: 0,
        };
        // SAFETY: one valid pollfd. POLLERR: nobody reads this program's output any more (a cancelled job).
        if unsafe { libc::poll(&mut stdout, 1, 0) } == 1 && stdout.revents & libc::POLLERR != 0 {
            return "whoever asked has gone";
        }
    }
    "the desktop asked for permission and nobody answered"
}

fn string(results: &Results, key: &str) -> Option<String> {
    String::try_from(results.get(key)?.try_clone().ok()?).ok()
}

/// Writes a PNG of the whole desktop to `path`.
pub async fn screenshot(path: &str) -> Result<(), String> {
    let conn = connect().await?;
    let results = request(
        &conn,
        "org.freedesktop.portal.Screenshot",
        "Screenshot",
        "zora",
        &("", options("zora", [("interactive", false.into())])),
    )
    .await?;
    let uri = string(&results, "uri").ok_or("the desktop portal gave no screenshot")?;
    let taken = local_path(&uri).ok_or_else(|| format!("not a local screenshot: {uri}"))?;
    // It saves its own copy among the person's pictures: move it. `path` keeps its private mode.
    let moved = std::fs::File::open(&taken).and_then(|mut from| {
        let mut to = std::fs::File::create(path)?;
        std::io::copy(&mut from, &mut to)
    });
    if let Err(e) = std::fs::remove_file(&taken) {
        return Err(format!(
            "the desktop left a copy at {}: {e}",
            taken.display()
        ));
    }
    moved
        .map(|_| ())
        .map_err(|e| format!("cannot save the screenshot: {e}"))
}

/// The path in a `file://` URI.
fn local_path(uri: &str) -> Option<PathBuf> {
    let mut out = Vec::new();
    let mut bytes = uri.strip_prefix("file://")?.bytes();
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            b
        });
    }
    out.starts_with(b"/")
        .then(|| std::ffi::OsString::from_vec(out).into())
}

/// A monitor the person agreed to share; it ends when this is dropped.
pub struct Cast {
    pub node: u32,
    pub remote: OwnedFd,
    _conn: zbus::Connection,
}

pub async fn cast() -> Result<Cast, String> {
    let conn = connect().await?;
    let new = options("zora_1", [("session_handle_token", "zora".into())]);
    let body = (new,);
    let results = match request(&conn, SCREENCAST, "CreateSession", "zora_1", &body).await {
        Ok(r) => r,
        // GNOME 46's portal crashes when a question is withdrawn, and is back a moment later.
        Err(_) => {
            tokio::time::sleep(Duration::from_secs(1)).await;
            request(&conn, SCREENCAST, "CreateSession", "zora_1", &body).await?
        }
    };
    let session = string(&results, "session_handle")
        .and_then(|s| OwnedObjectPath::try_from(s).ok())
        .ok_or("the desktop portal gave no session")?;

    // One monitor, with the pointer, remembered until revoked.
    let mut source = options(
        "zora_2",
        [
            ("types", 1u32.into()),
            ("multiple", false.into()),
            ("cursor_mode", 2u32.into()),
            ("persist_mode", 2u32.into()),
        ],
    );
    if let Some(token) = std::fs::read_to_string(token_path())
        .ok()
        .filter(|t| !t.is_empty())
    {
        source.insert("restore_token", token.into());
    }
    let body = (&session, source);
    request(&conn, SCREENCAST, "SelectSources", "zora_2", &body).await?;
    let body = (&session, "", options("zora_3", []));
    let results = request(&conn, SCREENCAST, "Start", "zora_3", &body).await?;
    // Each token works once and comes with the next one.
    if let Err(e) = save_token(&string(&results, "restore_token").unwrap_or_default()) {
        eprintln!("the desktop will ask again next time: {e}");
    }
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = results
        .get("streams")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    let node = streams
        .first()
        .ok_or("the desktop portal shared no screen")?
        .0;
    let remote = conn
        .call_method(
            Some(SERVICE),
            PATH,
            Some(SCREENCAST),
            "OpenPipeWireRemote",
            &(session, Options::new()),
        )
        .await
        .and_then(|m| m.body().deserialize::<OwnedFd>())
        .map_err(|e| format!("the desktop portal (OpenPipeWireRemote): {e}"))?;
    Ok(Cast {
        node,
        remote,
        _conn: conn,
    })
}

fn token_path() -> PathBuf {
    let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    std::env::var_os("XDG_STATE_HOME")
        .map_or_else(|| home().join(".local/state"), PathBuf::from)
        .join("zora/screencast-token")
}

fn save_token(token: &str) -> std::io::Result<()> {
    let path = token_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?
        .write_all(token.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_local_file_uris_only() {
        let path = |u| local_path(u).map(|p| p.display().to_string());
        assert_eq!(
            path("file:///home/a/Zdj%C4%99cia/Shot%201.png").as_deref(),
            Some("/home/a/Zdjęcia/Shot 1.png")
        );
        assert_eq!(path("https://x.dev/a.png"), None);
        assert_eq!(path("file://host/a.png"), None);
        assert_eq!(path("file:///a%2"), None);
    }
}

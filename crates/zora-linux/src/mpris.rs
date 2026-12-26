//! Linux media playback detection via FreeDesktop MPRIS2 over the D-Bus session bus.
//!
//! Checks whether any `org.mpris.MediaPlayer2.*` player currently reports `PlaybackStatus == "Playing"`.
//! Unlike raw PipeWire `Stream/Output/Audio` nodes (which browsers leave uncorked/running on silent tabs),
//! MPRIS2 reflects actual active media playback (Spotify, browsers playing video/audio, VLC, mpv, etc.)
//! across all Linux desktops without external CLI dependencies.

use std::time::Duration;
use zbus::zvariant::OwnedValue;

const TIMEOUT: Duration = Duration::from_millis(250);

/// Returns `true` if any MPRIS2 player on the session bus reports `PlaybackStatus == "Playing"`.
/// Bounded to 250 ms; returns `false` if D-Bus is unavailable or times out.
pub async fn is_media_playing() -> bool {
    tokio::time::timeout(TIMEOUT, check())
        .await
        .unwrap_or(false)
}

async fn check() -> bool {
    let Ok(conn) = zbus::Connection::session().await else {
        return false;
    };
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await
    else {
        return false;
    };
    let Ok(names) = reply.body().deserialize::<Vec<String>>() else {
        return false;
    };
    for name in names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
    {
        let Ok(msg) = conn
            .call_method(
                Some(name.as_str()),
                "/org/mpris/MediaPlayer2",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
            )
            .await
        else {
            continue;
        };
        if let Ok(val) = msg.body().deserialize::<OwnedValue>()
            && let Ok(status) = String::try_from(val)
            && status == "Playing"
        {
            return true;
        }
    }
    false
}

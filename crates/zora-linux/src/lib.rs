//! Linux plugins for zorad. The protocol logic they share lives in `zora-plugin`; this crate holds only the
//! OS side: the PipeWire dictation monitor, D-Bus notifications, the tray and `zora-platform`. Speech is `crates/zora-listen`.

#[cfg(target_os = "linux")]
pub mod desktop;
#[cfg(target_os = "linux")]
pub mod hypr;
#[cfg(target_os = "linux")]
pub mod mpris;
#[cfg(target_os = "linux")]
pub mod portal;
#[cfg(target_os = "linux")]
pub mod pw;

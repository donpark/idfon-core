pub mod abr;
#[cfg(target_os = "android")]
pub mod android;
mod audio_rendition;
mod av;
mod call_quality;
mod camera;
#[cfg(unix)]
pub mod client;
pub mod daemon;
mod forward;
pub mod health;
mod ink;
pub mod level;
pub mod liquid;
pub mod media;
mod mixer;
mod switches;
pub mod tiles;
pub mod util;
pub mod video;
mod video_rate;
pub mod voice_message;
/// `idfon_seal_*`: hybrid post-quantum sealing for the apps' doorbell and
/// Transfer to New iPhone (crates/idfon-seal; its `ffi` module documents the
/// C ABI). Re-exported so this library carries the symbols; the iPhone's
/// notification extension links idfon-seal's own static library instead.
pub use idfon_seal::ffi as seal;
#[cfg(any(target_os = "ios", target_os = "macos"))]
pub mod voice;

/// Notes allocation sizes for the stress tests (crates/idfon-stress).
#[cfg(test)]
#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

//! Call media adaptation policy, free of I/O.
//!
//! Each controller is a state machine: the caller feeds it samples and the
//! clock, and it answers with a decision. iroh-c-ffi drives them from a live
//! call; the [`sim`] module (feature `sim`) drives them from a model of a
//! link, an encoder and audio playout, so a change can be tried over many
//! links and seconds of simulated call in moments.
//!
//! - [`video_rung`]: which simulcast rung the viewer plays (climbs on proof).
//! - [`slide_down`]: the same choice for a 1:1 call whose publisher follows
//!   the link with its rate (starts on top).
//! - [`video_rate`]: the bitrate the publisher encodes at, for one viewer.
//! - [`forward_delay`]: how late a peer's video arrives, measured by the
//!   viewer and reported back to [`video_rate`].

pub mod call_quality;
pub mod forward_delay;
pub mod link;
#[cfg(feature = "sim")]
pub mod sim;
pub mod slide_down;
pub mod tile_budget;
pub mod upload_guard;
pub mod video_rate;
pub mod video_rung;

pub use link::LinkSample;

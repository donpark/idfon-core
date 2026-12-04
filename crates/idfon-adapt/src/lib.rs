//! Call media adaptation policy, free of I/O.
//!
//! Each controller is a state machine: the caller feeds it samples and the
//! clock, and it answers with a decision. iroh-c-ffi drives them from a live
//! call; the [`sim`] module (feature `sim`) drives them from a model of a
//! link, an encoder and audio playout, so a change can be tried over many
//! links and seconds of simulated call in moments.
//!
//! - [`video_rung`]: which simulcast rung the viewer plays.
//! - [`video_rate`]: the bitrate the publisher encodes at, for one viewer.

pub mod link;
#[cfg(feature = "sim")]
pub mod sim;
pub mod video_rate;
pub mod video_rung;

pub use link::LinkSample;

pub mod health;
pub mod live;
pub mod seam;
pub mod service;
pub mod video;
pub mod voice_message;

/// Notes allocation sizes for the stress tests (crates/idfon-stress).
#[cfg(test)]
#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

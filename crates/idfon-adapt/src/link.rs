//! What a call's network link says, sampled.

use std::time::Duration;

/// One sample of a call's link, as the transport's link sampler reports it
/// (iroh-live's `NetworkSample`, every 200 ms).
///
/// `Default` reads as a direct path with nothing measured yet: a path counts
/// as measured only once it has a round trip.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LinkSample {
    /// The smoothed round trip.
    pub rtt: Option<Duration>,
    /// The smallest round trip on the current path (the sampler starts it
    /// over on a path change).
    pub min_rtt: Option<Duration>,
    /// The fraction of packets lost, over the sampler's window.
    pub loss: Option<f64>,
    /// The transport's delivery-rate estimate, in bits per second.
    pub delivery: Option<u64>,
    /// Counts path changes: a new value is a new path.
    pub path_generation: u64,
    /// Whether the path goes through a relay.
    pub relayed: bool,
    /// What the session sent, in bits per second, over the sampler's window.
    pub send_rate: Option<u64>,
}

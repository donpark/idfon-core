//! Every ALPN idfon speaks, in one place.
//!
//! The form is `idfon/<protocol>/<version>`. One older protocol uses a
//! different spelling on the wire (`idfon-health/1`); its bytes cannot change
//! without breaking deployed apps, so it is listed here under its own name and
//! must not be copied as a pattern.
//!
//! Crates re-export the constant they serve (e.g. `idfon_h3::ALPN`), so code
//! written against those names keeps working.

/// Signed message frames (the daemon's message path).
pub const MESSAGE: &[u8] = b"idfon/message/1";
/// Account state sync between one account's devices.
pub const SYNC: &[u8] = b"idfon/sync/1";
/// MCP transport binding (`docs/mcp-transport.md`).
pub const MCP: &[u8] = b"idfon/mcp/1";
/// HTTP/3 over iroh (`idfon-h3`).
pub const HTTP3: &[u8] = b"idfon/http3/1";
/// Which protocol levels a build speaks, for two builds that share no message
/// protocol. Never change it: it is how a build that is out finds out.
pub const HELLO: &[u8] = b"idfon/hello/1";
/// Connection health probes. Legacy spelling: do not copy.
pub const HEALTH: &[u8] = b"idfon-health/1";

/// Every registered ALPN, for diagnostics and duplicate checks.
pub const ALL: &[&[u8]] = &[MESSAGE, SYNC, MCP, HTTP3, HELLO, HEALTH];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpns_are_unique_and_follow_the_form() {
        for (i, a) in ALL.iter().enumerate() {
            for b in &ALL[i + 1..] {
                assert_ne!(a, b);
            }
            let text = std::str::from_utf8(a).unwrap();
            let legacy = *a == HEALTH;
            assert!(
                legacy || (text.starts_with("idfon/") && text.matches('/').count() == 2),
                "{text}"
            );
        }
    }
}

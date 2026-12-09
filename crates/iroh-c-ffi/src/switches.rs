//! Remote switches: features the project can turn off in every shipped build,
//! including builds people decline to update.
//!
//! HEVC (H.265) is covered by patent pools. The apps encode it with the OS's
//! own VideoToolbox encoder, but if a license question ever means idfon must
//! stop sending it, an update that removes it is not enough: someone could keep
//! an old build to keep HEVC. So HEVC is fail-closed. A build encodes it only
//! while a TXT record at [`HOST`] says `hevc=1` and that answer is under a day
//! old. No answer yet, a failed lookup, or a stale answer means H.264.
//!
//! To turn HEVC off everywhere, set the record to `hevc=0` or delete it (iroh's
//! resolver answers a missing name with no records, which reads as off). A
//! running process asks again at most an hour after its last answer, at its
//! next call. Only a lookup that fails (no network, blocked DNS) keeps the last
//! `hevc=1`, for up to a day. Decoding is not switched: once no build sends
//! HEVC, nothing decodes it.
//!
//! The record lives in the idfon.net zone (DigitalOcean DNS):
//! `doctl compute domain records create idfon.net --record-type TXT
//! --record-name _features --record-data "hevc=1" --record-ttl 300`.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The TXT record that holds the switches: whitespace-separated `name=value`.
pub(crate) const HOST: &str = "_features.idfon.net";
/// How long a `hevc=1` answer lasts without a fresh one.
const VALID: Duration = Duration::from_secs(24 * 60 * 60);
/// How long after an answer a process asks again.
const RECHECK: Duration = Duration::from_secs(60 * 60);
/// How long after a failed lookup a process asks again.
const RETRY: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
struct Switches {
    /// When a lookup last answered `hevc=1`; `None` after any other answer.
    hevc_yes_at: Option<Instant>,
    /// When the next lookup is due; `None` before the first.
    next_check: Option<Instant>,
    in_flight: bool,
}

impl Switches {
    fn hevc(&self, now: Instant) -> bool {
        self.hevc_yes_at
            .is_some_and(|at| now.saturating_duration_since(at) < VALID)
    }

    fn due(&self, now: Instant) -> bool {
        !self.in_flight && self.next_check.is_none_or(|at| now >= at)
    }

    /// Records a lookup's outcome: `Some(hevc)` for an answer, `None` for a
    /// failed lookup, which keeps the last `yes` until it goes stale.
    fn record(&mut self, now: Instant, answer: Option<bool>) {
        self.in_flight = false;
        match answer {
            Some(true) => self.hevc_yes_at = Some(now),
            Some(false) => self.hevc_yes_at = None,
            None => {}
        }
        self.next_check = Some(now + if answer.is_some() { RECHECK } else { RETRY });
    }
}

static SWITCHES: Mutex<Switches> = Mutex::new(Switches {
    hevc_yes_at: None,
    next_check: None,
    in_flight: false,
});
/// Whether the process's first lookup has finished, answered or not.
static SETTLED: LazyLock<tokio::sync::watch::Sender<bool>> = LazyLock::new(|| tokio::sync::watch::Sender::new(false));

fn switches() -> std::sync::MutexGuard<'static, Switches> {
    SWITCHES.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Whether this build may encode HEVC now.
pub(crate) fn hevc() -> bool {
    switches().hevc(Instant::now())
}

/// Starts a lookup in the background when one is due. Cheap otherwise.
pub(crate) fn refresh() {
    // Unit tests stay off the network; the switch is fail-closed there.
    if cfg!(test) {
        return;
    }
    {
        let mut switches = switches();
        if !switches.due(Instant::now()) {
            return;
        }
        switches.in_flight = true;
    }
    crate::util::TOKIO_EXECUTOR.spawn(async {
        let answer = match iroh::dns::DnsResolver::new().lookup_txt(HOST, LOOKUP_TIMEOUT).await {
            Ok(records) => Some(parse_hevc(records.map(|record| record.to_string()))),
            Err(err) => {
                tracing::info!(target: "quality", %err, "feature switches unreachable");
                None
            }
        };
        switches().record(Instant::now(), answer);
        tracing::info!(target: "quality", hevc = ?answer, "feature switches");
        SETTLED.send_replace(true);
    });
}

/// Waits up to `limit` for the process's first lookup to finish, so the first
/// call after launch does not fall back to H.264 only because the answer was
/// still on its way. Later lookups never block.
pub(crate) async fn first_answer(limit: Duration) {
    let mut settled = SETTLED.subscribe();
    let _ = tokio::time::timeout(limit, settled.wait_for(|settled| *settled)).await;
}

/// Whether the TXT strings switch HEVC on: `hevc=1` in any of them.
fn parse_hevc(records: impl Iterator<Item = String>) -> bool {
    let mut hevc = false;
    for record in records {
        for pair in record.split_whitespace() {
            if let Some(value) = pair.strip_prefix("hevc=") {
                hevc = value == "1";
            }
        }
    }
    hevc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(strings: &[&str]) -> impl Iterator<Item = String> {
        strings.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn only_hevc_1_switches_hevc_on() {
        assert!(parse_hevc(records(&["hevc=1"])));
        assert!(parse_hevc(records(&["other=x hevc=1"])));
        assert!(parse_hevc(records(&["other=x", "hevc=1"])));
        assert!(!parse_hevc(records(&["hevc=0"])));
        assert!(!parse_hevc(records(&["hevc=yes"])));
        assert!(!parse_hevc(records(&["hevc"])));
        assert!(!parse_hevc(records(&[])));
    }

    #[test]
    fn hevc_is_off_until_a_lookup_says_yes() {
        let now = Instant::now();
        let mut switches = Switches::default();
        assert!(!switches.hevc(now));
        assert!(switches.due(now));
        switches.record(now, None);
        assert!(!switches.hevc(now), "a failed first lookup must not switch HEVC on");
        switches.record(now, Some(true));
        assert!(switches.hevc(now));
    }

    #[test]
    fn a_no_switches_hevc_off_at_once() {
        let now = Instant::now();
        let mut switches = Switches::default();
        switches.record(now, Some(true));
        switches.record(now + Duration::from_secs(1), Some(false));
        assert!(!switches.hevc(now + Duration::from_secs(1)));
    }

    #[test]
    fn a_yes_goes_stale_without_a_fresh_one() {
        let now = Instant::now();
        let mut switches = Switches::default();
        switches.record(now, Some(true));
        // Lookups that fail (a blocked or unreachable record) keep the last yes
        // only until it is a day old.
        switches.record(now + Duration::from_secs(3_600), None);
        assert!(switches.hevc(now + VALID - Duration::from_secs(1)));
        assert!(!switches.hevc(now + VALID));
    }

    #[test]
    fn lookups_recheck_hourly_and_retry_a_failure_sooner() {
        let now = Instant::now();
        let mut switches = Switches {
            in_flight: true,
            ..Switches::default()
        };
        assert!(!switches.due(now), "one lookup at a time");
        switches.record(now, Some(true));
        assert!(!switches.due(now + RECHECK - Duration::from_secs(1)));
        assert!(switches.due(now + RECHECK));
        switches.record(now, None);
        assert!(!switches.due(now + RETRY - Duration::from_secs(1)));
        assert!(switches.due(now + RETRY));
    }
}

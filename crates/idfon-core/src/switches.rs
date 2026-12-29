//! Remote switches: what the project can change in every shipped build,
//! including builds people decline to update. One DNS record holds them: the
//! HEVC switch, and the regions with a relay (`relays=icn,ewr`,
//! [`crate::relay_list`]).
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
//! `hevc=1`, for up to a day of wall-clock time. A lookup that never finishes
//! is given up after 30 s, and the next call asks again. Decoding is not
//! switched: once no build sends HEVC, nothing decodes it.
//!
//! The record lives in the idfon.net zone (DigitalOcean DNS):
//! `doctl compute domain records create idfon.net --record-type TXT
//! --record-name _features --record-data "hevc=1" --record-ttl 300`.
//!
//! Who asks: a process whose endpoints use idfon's relays, for as long as it
//! runs ([`keep_fresh`]), and the apps when they come to the front or a call
//! starts ([`refresh`]).

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

/// The TXT record that holds the switches: whitespace-separated `name=value`.
pub const HOST: &str = "_features.idfon.net";
/// How long a `hevc=1` answer lasts without a fresh one.
const VALID: Duration = Duration::from_secs(24 * 60 * 60);
/// How long after an answer a process asks again.
const RECHECK: Duration = Duration::from_secs(60 * 60);
/// How long after a failed lookup a process asks again.
const RETRY: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a lookup may stay in flight before it counts as lost and the
/// next refresh asks again: ten times its timeout. A lookup whose task never
/// finished (suspended mid-flight, or dropped with its runtime) otherwise
/// blocked every later one for the life of the process.
const IN_FLIGHT_MAX: Duration = Duration::from_secs(30);

/// Every time here is wall-clock time. `Instant` stops while an Apple device
/// sleeps, so a day measured in it could last many days of real time; and a
/// clock that moved back (a time it cannot measure from) reads as stale,
/// due and lost: fail closed, ask again.
#[derive(Debug, Default)]
struct Switches {
    /// When a lookup last answered `hevc=1`; `None` after any other answer.
    hevc_yes_at: Option<SystemTime>,
    /// When the last lookup finished and how long until the next is due;
    /// `None` before the first.
    checked: Option<(SystemTime, Duration)>,
    /// When the lookup in flight started; `None` when none is.
    in_flight: Option<SystemTime>,
}

/// How long since `at`, by the wall clock; `None` when the clock is behind
/// it (it moved back).
fn since(now: SystemTime, at: SystemTime) -> Option<Duration> {
    now.duration_since(at).ok()
}

impl Switches {
    fn hevc(&self, now: SystemTime) -> bool {
        self.hevc_yes_at
            .and_then(|at| since(now, at))
            .is_some_and(|age| age < VALID)
    }

    /// Whether a lookup in flight has been out longer than
    /// [`IN_FLIGHT_MAX`]: lost, and no longer in the way.
    fn lookup_lost(&self, now: SystemTime) -> bool {
        self.in_flight
            .is_some_and(|at| since(now, at).is_none_or(|out| out >= IN_FLIGHT_MAX))
    }

    fn due(&self, now: SystemTime) -> bool {
        if self.in_flight.is_some() && !self.lookup_lost(now) {
            return false;
        }
        self.due_in(now).is_zero()
    }

    /// How long until the last answer is old enough to ask again.
    fn due_in(&self, now: SystemTime) -> Duration {
        self.checked
            .and_then(|(at, wait)| Some(wait.saturating_sub(since(now, at)?)))
            .unwrap_or_default()
    }

    /// A lookup starts at `now`.
    fn start(&mut self, now: SystemTime) {
        self.in_flight = Some(now);
    }

    /// Records a lookup's outcome: `Some(hevc)` for an answer, `None` for a
    /// failed lookup, which keeps the last `yes` until it goes stale.
    fn record(&mut self, now: SystemTime, answer: Option<bool>) {
        self.in_flight = None;
        match answer {
            Some(true) => self.hevc_yes_at = Some(now),
            Some(false) => self.hevc_yes_at = None,
            None => {}
        }
        self.checked = Some((now, if answer.is_some() { RECHECK } else { RETRY }));
    }
}

// carried-state: scope=cache, ends=a yes expires after VALID (24 h, wall clock);
// refresh() asks again after RECHECK or RETRY
static SWITCHES: Mutex<Switches> = Mutex::new(Switches {
    hevc_yes_at: None,
    checked: None,
    in_flight: None,
});
/// Whether the process's first lookup has finished, answered or not.
// carried-state: scope=launch, ends=never reset, by design: only says the launch's first lookup finished
static SETTLED: LazyLock<tokio::sync::watch::Sender<bool>> = LazyLock::new(|| tokio::sync::watch::Sender::new(false));

fn switches() -> std::sync::MutexGuard<'static, Switches> {
    SWITCHES.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Whether this build may encode HEVC now.
pub fn hevc() -> bool {
    switches().hevc(SystemTime::now())
}

/// Starts a lookup on `runtime`, made only then, when one is due. Cheap
/// otherwise.
pub fn refresh(runtime: &LazyLock<tokio::runtime::Runtime>) {
    if start_due() {
        runtime.spawn(look_up());
    }
}

/// Asks now, and again whenever the last answer is an hour old, until it is
/// dropped. After a failure it waits longer each time, up to that hour: a
/// device can be offline for days.
pub async fn keep_fresh() {
    let mut patience = RETRY;
    loop {
        if start_due() {
            patience = if look_up().await {
                RETRY
            } else {
                (patience * 2).min(RECHECK)
            };
        }
        let due_in = switches().due_in(SystemTime::now());
        tokio::time::sleep(due_in.max(patience)).await;
    }
}

/// Marks a lookup started when one is due; the caller then runs [`look_up`].
fn start_due() -> bool {
    // Tests stay off the network; the HEVC switch is fail-closed there.
    if crate::relay::on_loopback() {
        return false;
    }
    let mut switches = switches();
    let now = SystemTime::now();
    if !switches.due(now) {
        return false;
    }
    if switches.lookup_lost(now) {
        tracing::info!(target: "quality", "feature switch lookup never finished; asking again");
    }
    switches.start(now);
    true
}

/// Asks once. False when nothing answered.
async fn look_up() -> bool {
    let answer = match iroh::dns::DnsResolver::new().lookup_txt(HOST, LOOKUP_TIMEOUT).await {
        Ok(records) => Some(parse(records.map(|record| record.to_string()))),
        Err(err) => {
            tracing::info!(target: "quality", %err, "feature switches unreachable");
            None
        }
    };
    tracing::info!(target: "quality", ?answer, "feature switches");
    switches().record(SystemTime::now(), answer.as_ref().map(|answer| answer.hevc));
    SETTLED.send_replace(true);
    let answered = answer.is_some();
    if let Some(regions) = answer.and_then(|answer| answer.relays) {
        crate::relay_list::answered(regions);
    }
    answered
}

/// Waits up to `limit` for the process's first lookup to finish, so the first
/// call after launch does not fall back to H.264 only because the answer was
/// still on its way. Later lookups never block.
pub async fn first_answer(limit: Duration) {
    let mut settled = SETTLED.subscribe();
    let _ = tokio::time::timeout(limit, settled.wait_for(|settled| *settled)).await;
}

/// What the TXT strings say.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
    /// `hevc=1`; anything else, or nothing, is off.
    hevc: bool,
    /// The regions of `relays=`; `None` when it isn't there or names none,
    /// which changes nothing.
    relays: Option<Vec<String>>,
}

fn parse(records: impl Iterator<Item = String>) -> Answer {
    let mut answer = Answer::default();
    for record in records {
        for pair in record.split_whitespace() {
            if let Some(value) = pair.strip_prefix("hevc=") {
                answer.hevc = value == "1";
            } else if let Some(value) = pair.strip_prefix("relays=") {
                answer.relays = crate::relay_list::parse(value);
            }
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(strings: &[&str]) -> impl Iterator<Item = String> {
        strings.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn only_hevc_1_switches_hevc_on() {
        let hevc = |strings: &[&str]| parse(records(strings)).hevc;
        assert!(hevc(&["hevc=1"]));
        assert!(hevc(&["other=x hevc=1"]));
        assert!(hevc(&["other=x", "hevc=1"]));
        assert!(!hevc(&["hevc=0"]));
        assert!(!hevc(&["hevc=yes"]));
        assert!(!hevc(&["hevc"]));
        assert!(!hevc(&[]));
    }

    /// The two share a record, and neither changes what the other says.
    #[test]
    fn relays_stand_beside_the_hevc_switch() {
        let both = parse(records(&["hevc=1 relays=icn,sjc"]));
        assert!(both.hevc);
        assert_eq!(both.relays, Some(vec!["icn".to_string(), "sjc".to_string()]));
        for silent in [&["hevc=1"][..], &["hevc=1 relays="], &["relays=evil.example"], &[]] {
            assert_eq!(parse(records(silent)).relays, None, "{silent:?}");
        }
    }

    #[test]
    fn hevc_is_off_until_a_lookup_says_yes() {
        let now = SystemTime::now();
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
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.record(now, Some(true));
        switches.record(now + Duration::from_secs(1), Some(false));
        assert!(!switches.hevc(now + Duration::from_secs(1)));
    }

    /// The day is measured by the wall clock (`Instant` stops while an
    /// Apple device sleeps, so a day there could last many).
    #[test]
    fn a_yes_goes_stale_without_a_fresh_one() {
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.record(now, Some(true));
        // Lookups that fail (a blocked or unreachable record) keep the last yes
        // only until it is a day old.
        switches.record(now + Duration::from_secs(3_600), None);
        assert!(switches.hevc(now + VALID - Duration::from_secs(1)));
        assert!(!switches.hevc(now + VALID));
    }

    /// A clock that moved back cannot say how old a yes is: stale, and due.
    #[test]
    fn a_clock_that_moved_back_reads_stale_and_due() {
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.record(now, Some(true));
        let earlier = now - Duration::from_secs(60);
        assert!(!switches.hevc(earlier), "fail closed");
        assert!(switches.due(earlier), "ask again");
    }

    #[test]
    fn lookups_recheck_hourly_and_retry_a_failure_sooner() {
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.start(now);
        assert!(!switches.due(now), "one lookup at a time");
        switches.record(now, Some(true));
        assert!(!switches.due(now + RECHECK - Duration::from_secs(1)));
        assert!(switches.due(now + RECHECK));
        switches.record(now, None);
        assert!(!switches.due(now + RETRY - Duration::from_secs(1)));
        assert!(switches.due(now + RETRY));
    }

    /// A lookup that never finishes (its task suspended or dropped) stops
    /// blocking the next one after a while.
    #[test]
    fn a_lookup_that_never_finishes_is_asked_again() {
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.start(now);
        assert!(!switches.due(now + IN_FLIGHT_MAX - Duration::from_secs(1)));
        assert!(!switches.lookup_lost(now + IN_FLIGHT_MAX - Duration::from_secs(1)));
        assert!(switches.lookup_lost(now + IN_FLIGHT_MAX));
        assert!(switches.due(now + IN_FLIGHT_MAX), "lost: asked again");
        // The lost lookup's answer, if it ever comes, still records.
        switches.start(now + IN_FLIGHT_MAX);
        switches.record(now + IN_FLIGHT_MAX, Some(true));
        assert!(switches.hevc(now + IN_FLIGHT_MAX));
        assert!(!switches.due(now + IN_FLIGHT_MAX));
    }
}

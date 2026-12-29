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
//! To turn HEVC off everywhere, set the record to `hevc=0` or delete it (a name
//! that doesn't exist reads as off, too; the relays it named stay). A running
//! process asks again at most an hour after its last answer, at its next call.
//! Only a lookup that fails (no network, blocked DNS) keeps the last
//! `hevc=1`, for up to a day of wall-clock time. A lookup that never finishes
//! is given up after 30 s, and the next call asks again. Decoding is not
//! switched: once no build sends HEVC, nothing decodes it.
//!
//! The record lives in the idfon.net zone (DigitalOcean DNS):
//! `doctl compute domain records create idfon.net --record-type TXT
//! --record-name _features --record-data "hevc=1" --record-ttl 300`.
//!
//! Who asks: a process whose endpoints use idfon's relays, for as long as it
//! runs ([`keep_fresh`]), and the apps when they come to the front
//! ([`refresh`]) or a call starts ([`refresh_for_call`]).

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use iroh::dns::{DnsError, DnsResolver};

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
    /// When the last lookup finished, and whether it answered; `None` before
    /// the first.
    checked: Option<(SystemTime, bool)>,
    /// When the lookup in flight started; `None` when none is.
    in_flight: Option<SystemTime>,
    /// A call has waited for an answer since the last one came.
    waited: bool,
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

    /// Whether a lookup is out that may still finish.
    fn asking(&self, now: SystemTime) -> bool {
        self.in_flight.is_some() && !self.lookup_lost(now)
    }

    fn due(&self, now: SystemTime) -> bool {
        !self.asking(now) && self.due_in(now).is_zero()
    }

    /// Whether HEVC is off only for want of an answer: no lookup has finished,
    /// the last one failed, or the last yes is too old (a no clears it).
    fn undecided(&self, now: SystemTime) -> bool {
        let answered = matches!(self.checked, Some((_, true)));
        !self.hevc(now) && (self.hevc_yes_at.is_some() || !answered)
    }

    /// [`Self::due`] for a call, which settles its codec once: a failure
    /// before it (at start, say, with the network not up yet) is asked again
    /// at once.
    fn due_for_call(&self, now: SystemTime) -> bool {
        self.due(now) || (self.undecided(now) && !self.asking(now))
    }

    /// Whether a call should wait for the lookup in flight. Once until
    /// something answers: where the lookup is blocked, every call would start
    /// late for nothing.
    fn wait_for_call(&mut self, now: SystemTime) -> bool {
        let wait = !self.waited && self.undecided(now) && self.asking(now);
        self.waited |= wait;
        wait
    }

    /// How long until the last answer is old enough to ask again.
    fn due_in(&self, now: SystemTime) -> Duration {
        self.checked
            .and_then(|(at, answered)| {
                let wait = if answered { RECHECK } else { RETRY };
                Some(wait.saturating_sub(since(now, at)?))
            })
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
        self.checked = Some((now, answer.is_some()));
        self.waited &= answer.is_none();
    }
}

// carried-state: scope=cache, ends=a yes expires after VALID (24 h, wall clock);
// refresh() asks again after RECHECK or RETRY
static SWITCHES: Mutex<Switches> = Mutex::new(Switches {
    hevc_yes_at: None,
    checked: None,
    in_flight: None,
    waited: false,
});
/// Says that a lookup finished, answered or not.
// carried-state: scope=launch, ends=holds nothing: only wakes who waits for a lookup
static FINISHED: LazyLock<tokio::sync::watch::Sender<()>> = LazyLock::new(|| tokio::sync::watch::Sender::new(()));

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
    if start(Switches::due) {
        runtime.spawn(look_up());
    }
}

/// [`refresh`] for a call that starts with video: also when the last lookup
/// failed a moment ago.
pub fn refresh_for_call(runtime: &LazyLock<tokio::runtime::Runtime>) {
    if start(Switches::due_for_call) {
        runtime.spawn(look_up());
    }
}

/// Asks now, and again whenever the last answer is an hour old, until it is
/// dropped. After a failure it waits longer each time, up to that hour: a
/// device can be offline for days.
pub async fn keep_fresh() {
    let mut patience = RETRY;
    loop {
        if start(Switches::due) {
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

/// Marks a lookup started when `due` says so; the caller then runs
/// [`look_up`].
fn start(due: fn(&Switches, SystemTime) -> bool) -> bool {
    // Tests stay off the network; the HEVC switch is fail-closed there.
    if crate::relay::on_loopback() {
        return false;
    }
    let mut switches = switches();
    let now = SystemTime::now();
    if !due(&switches, now) {
        return false;
    }
    if switches.lookup_lost(now) {
        tracing::info!(target: "quality", "feature switch lookup never finished; asking again");
    }
    switches.start(now);
    true
}

async fn look_up() -> bool {
    ask(&DnsResolver::new()).await
}

/// Asks `resolver` once and takes in what it says. False when nothing answered.
pub async fn ask(resolver: &DnsResolver) -> bool {
    let answer = match resolver.lookup_txt(HOST, LOOKUP_TIMEOUT).await {
        Ok(records) => Some(parse(records.map(|record| record.to_string()))),
        // The record was deleted: an answer without any TXT string, not a
        // failure, which would keep HEVC on for up to a day.
        Err(DnsError::NxDomain { .. }) => Some(Answer::default()),
        Err(err) => {
            tracing::info!(target: "quality", %err, "feature switches unreachable");
            None
        }
    };
    take_in(answer)
}

/// A lookup finished, with `answer` or without one.
fn take_in(answer: Option<Answer>) -> bool {
    tracing::info!(target: "quality", ?answer, "feature switches");
    switches().record(SystemTime::now(), answer.as_ref().map(|answer| answer.hevc));
    FINISHED.send_replace(());
    let answered = answer.is_some();
    if let Some(regions) = answer.and_then(|answer| answer.relays) {
        crate::relay_list::answered(regions);
    }
    answered
}

/// Waits up to `limit` for the lookup in flight when nothing has answered yet,
/// so a call does not fall back to H.264 only because the answer was still on
/// its way. Once until something answers; later lookups never block.
pub async fn answer_for_call(limit: Duration) {
    let mut finished = FINISHED.subscribe();
    if switches().wait_for_call(SystemTime::now()) {
        let _ = tokio::time::timeout(limit, finished.changed()).await;
    }
}

/// What the TXT strings say.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
    /// `hevc=1`; anything else, or nothing, is off.
    hevc: bool,
    /// The regions of `relays=`; none when the record has no such word. `None`
    /// changes nothing: no record of ours, or a `relays=` that names none.
    relays: Option<Vec<String>>,
}

fn parse(records: impl Iterator<Item = String>) -> Answer {
    let mut hevc = None;
    let mut relays = None;
    for record in records {
        for pair in record.split_whitespace() {
            if let Some(value) = pair.strip_prefix("hevc=") {
                hevc = Some(value == "1");
            } else if let Some(value) = pair.strip_prefix("relays=") {
                relays = Some(crate::relay_list::parse(value));
            }
        }
    }
    Answer {
        hevc: hevc.unwrap_or_default(),
        relays: relays.unwrap_or_else(|| hevc.map(|_| Vec::new())),
    }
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

    /// The two share a record, and neither changes what the other says. Our
    /// record without `relays=` names none, which clears a forged list; a
    /// record that isn't ours, or a slip in it, says nothing.
    #[test]
    fn relays_stand_beside_the_hevc_switch() {
        let both = parse(records(&["hevc=1 relays=icn,sjc"]));
        assert!(both.hevc);
        assert_eq!(both.relays, Some(vec!["icn".to_string(), "sjc".to_string()]));
        for none in [&["hevc=1"][..], &["other=x", "hevc=0"]] {
            assert_eq!(parse(records(none)).relays, Some(Vec::new()), "{none:?}");
        }
        for silent in [&["hevc=1 relays="][..], &["relays=evil.example"], &["other=x"], &[]] {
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

    /// A lookup that failed as the app started must not cost the call right
    /// after it its codec: the call asks again and waits. Where the lookup
    /// keeps failing, only the first call pays for the wait.
    #[test]
    fn a_call_asks_again_after_a_failure_and_waits_once() {
        let now = SystemTime::now();
        let mut switches = Switches::default();
        switches.start(now);
        assert!(!switches.due_for_call(now), "one lookup at a time");
        switches.record(now, None);
        assert!(!switches.due(now), "only a call asks again at once");
        assert!(switches.due_for_call(now));
        assert!(!switches.wait_for_call(now), "nothing to wait for");

        switches.start(now);
        assert!(switches.wait_for_call(now));
        switches.record(now, None);
        switches.start(now);
        assert!(!switches.wait_for_call(now), "a second call doesn't wait");

        for answer in [true, false] {
            switches.record(now, Some(answer));
            assert!(!switches.due_for_call(now), "answered");
            switches.start(now + RECHECK);
            assert!(!switches.wait_for_call(now + RECHECK), "the last answer does");
        }
        // The yes ran out: while nothing answered, or in a day of suspension.
        for failure in [true, false] {
            switches.record(now, Some(true));
            if failure {
                switches.record(now + VALID, None);
            }
            assert!(switches.due_for_call(now + VALID));
            switches.start(now + VALID);
            assert!(switches.wait_for_call(now + VALID), "after a failure: {failure}");
        }
    }

    /// The wait ends with the lookup, answered or not, and at the limit.
    #[tokio::test(start_paused = true)]
    async fn a_call_goes_on_as_soon_as_the_lookup_finishes() {
        let limit = Duration::from_millis(500);
        let wait = || async {
            let started = tokio::time::Instant::now();
            answer_for_call(limit).await;
            started.elapsed()
        };
        assert_eq!(wait().await, Duration::ZERO, "nothing asked");
        let yes = Answer {
            hevc: true,
            relays: None,
        };
        for answer in [None, Some(yes)] {
            *switches() = Switches::default();
            switches().start(SystemTime::now());
            let lookup = async {
                tokio::time::sleep(limit / 5).await;
                take_in(answer)
            };
            let (waited, answered) = tokio::join!(wait(), lookup);
            assert!(waited >= limit / 5 && waited < limit / 2, "{waited:?}");
            assert_eq!(hevc(), answered);
        }
        *switches() = Switches::default();
        switches().start(SystemTime::now());
        assert!(wait().await >= limit);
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

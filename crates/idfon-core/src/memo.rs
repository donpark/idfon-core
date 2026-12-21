//! Memos: values kept past the operation that made them, to steer a later
//! one (a remembered rate, a "seen" date, a learned preference). A memo
//! records when it was written (wall-clock seconds, which keep counting
//! while a phone sleeps, unlike `Instant`) and by which version of the logic
//! that writes and reads it, so a read can drop one that is too old or that
//! older logic wrote. Bump the version with any change to what the value
//! means or how it is written: values the old logic wrote stop counting,
//! however fresh. docs/carried-state.md.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A clock set back further than this makes a memo "written in the future":
/// it can't be dated, so it doesn't count.
pub const CLOCK_SLACK: Duration = Duration::from_secs(5 * 60);

/// A moment read on both clocks, for windows that run while a process
/// lives: `Instant` ignores clock changes but stops while an Apple device
/// sleeps, so a window timed by it alone runs on for as long as the device
/// slept (a 10-minute spacing that an hour asleep never ends, a 30 s send
/// deadline that a locked phone stretches to minutes). The wall clock keeps
/// counting through sleep. [`Stamp::elapsed`] takes the longer of the two;
/// when the wall clock was set back past the stamp, `Instant`'s alone.
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    mono: std::time::Instant,
    wall: SystemTime,
}

impl Stamp {
    pub fn now() -> Self {
        Stamp {
            mono: std::time::Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// Time since the stamp: the longer of `Instant`'s and the wall clock's.
    pub fn elapsed(&self) -> Duration {
        let mono = self.mono.elapsed();
        self.wall.elapsed().map_or(mono, |wall| mono.max(wall))
    }
}

/// A value with the time and the logic version it was written with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memo<T> {
    pub value: T,
    /// Unix seconds.
    pub written_at: u64,
    pub version: u32,
}

/// Where a memo stands, judged by [`Slot::judge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Current {
        age: Duration,
    },
    /// Written by another version of the logic (older, or newer after a
    /// downgrade).
    OtherVersion(u32),
    Expired {
        age: Duration,
    },
    /// Dated after now beyond [`CLOCK_SLACK`] (the clock was set back).
    Future,
}

impl Status {
    pub fn counts(self) -> bool {
        matches!(self, Status::Current { .. })
    }
}

/// What makes a memo current: the version of its logic and how long it
/// holds. Every memo expires; a value the user chose is a setting, not a memo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub version: u32,
    pub max_age: Duration,
}

impl Slot {
    pub const fn new(version: u32, max_age: Duration) -> Self {
        assert!(version > 0, "memo versions start at 1");
        assert!(max_age.as_secs() > 0, "a memo needs an expiry");
        Slot { version, max_age }
    }

    /// A memo of `value` written now by this slot's version.
    pub fn write<T>(&self, value: T) -> Memo<T> {
        self.write_at(value, SystemTime::now())
    }

    pub fn write_at<T>(&self, value: T, now: SystemTime) -> Memo<T> {
        Memo {
            value,
            written_at: unix_secs(now),
            version: self.version,
        }
    }

    pub fn judge<T>(&self, memo: &Memo<T>, now: SystemTime) -> Status {
        if memo.version != self.version {
            return Status::OtherVersion(memo.version);
        }
        let now = unix_secs(now);
        if memo.written_at > now + CLOCK_SLACK.as_secs() {
            return Status::Future;
        }
        let age = Duration::from_secs(now.saturating_sub(memo.written_at));
        if age >= self.max_age {
            Status::Expired { age }
        } else {
            Status::Current { age }
        }
    }

    /// The memo's value if it is current now, else `None`.
    pub fn read<T>(&self, memo: Memo<T>) -> Option<T> {
        self.read_at(memo, SystemTime::now())
    }

    pub fn read_at<T>(&self, memo: Memo<T>, now: SystemTime) -> Option<T> {
        self.judge(&memo, now).counts().then_some(memo.value)
    }

    /// Parse a stored memo and keep its value only if it is current. Anything
    /// unreadable (an older format, corrupt data) doesn't count.
    pub fn read_json<T: for<'de> Deserialize<'de>>(&self, json: &str, now: SystemTime) -> Option<T> {
        serde_json::from_str::<Memo<T>>(json)
            .ok()
            .and_then(|memo| self.read_at(memo, now))
    }
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: Slot = Slot::new(2, Duration::from_secs(60));

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_fresh_memo_of_this_version_counts() {
        let memo = SLOT.write_at(7u32, at(1_000));
        assert_eq!(
            SLOT.judge(&memo, at(1_030)),
            Status::Current {
                age: Duration::from_secs(30)
            }
        );
        assert_eq!(SLOT.read_at(memo, at(1_030)), Some(7));
    }

    #[test]
    fn older_logic_voids_fresh_values() {
        let old = Slot::new(1, Duration::from_secs(60)).write_at(7u32, at(1_000));
        assert_eq!(SLOT.judge(&old, at(1_001)), Status::OtherVersion(1));
        assert_eq!(SLOT.read_at(old, at(1_001)), None);
    }

    #[test]
    fn expired_and_future_memos_do_not_count() {
        let memo = SLOT.write_at(7u32, at(1_000));
        assert_eq!(
            SLOT.judge(&memo, at(1_060)),
            Status::Expired {
                age: Duration::from_secs(60)
            }
        );
        assert_eq!(SLOT.judge(&memo, at(1_000 - CLOCK_SLACK.as_secs() - 1)), Status::Future);
        assert!(
            SLOT.judge(&memo, at(1_000 - 60)).counts(),
            "within the clock slack it counts"
        );
    }

    #[test]
    fn unreadable_json_does_not_count() {
        assert_eq!(
            SLOT.read_json::<u32>("{\"bps\":500}", at(1_000)),
            None,
            "an older format"
        );
        let json = serde_json::to_string(&SLOT.write_at(7u32, at(1_000))).unwrap();
        assert_eq!(SLOT.read_json::<u32>(&json, at(1_010)), Some(7));
    }

    #[test]
    fn a_stamp_counts_the_longer_clock() {
        let now = Stamp::now();
        assert!(now.elapsed() < Duration::from_secs(5));
        // The wall clock went on while Instant stood still (a device asleep).
        let slept = Stamp {
            mono: std::time::Instant::now(),
            wall: SystemTime::now() - Duration::from_secs(3600),
        };
        assert!(slept.elapsed() >= Duration::from_secs(3600));
        // The wall clock was set back past the stamp: Instant alone.
        let set_back = Stamp {
            mono: std::time::Instant::now(),
            wall: SystemTime::now() + Duration::from_secs(3600),
        };
        assert!(set_back.elapsed() < Duration::from_secs(5));
    }
}

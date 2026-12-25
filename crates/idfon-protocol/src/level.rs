//! The peer protocol level: how two builds that no longer share a wire format
//! find out, instead of failing in silence (docs/protocol.md "Protocol level").
//!
//! One integer covers everything two people's devices say to each other. Raise
//! [`LEVEL`] with a change an older build can't handle, and [`LEAST`] when an
//! old format is dropped. A field older builds ignore raises nothing.

use serde::{Deserialize, Deserializer, Serialize};

/// What this build speaks. 1 is the first public build.
pub const LEVEL: u32 = 1;
/// The lowest level this build still speaks with.
pub const LEAST: u32 = 1;

/// What a build speaks: every level from `least` to `speaks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Levels {
    pub speaks: u32,
    pub least: u32,
}

/// Which side has to update before the two can talk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behind {
    Us,
    Them,
}

impl Levels {
    /// This build's. A debug build takes `IDFON_TEST_LEVELS` (`speaks-least`)
    /// instead, to try a pair with a gap.
    pub fn ours() -> Self {
        let test = cfg!(debug_assertions)
            .then(|| std::env::var("IDFON_TEST_LEVELS").ok())
            .flatten();
        test.as_deref().and_then(Self::read).unwrap_or(Self {
            speaks: LEVEL,
            least: LEAST,
        })
    }

    /// `speaks-least`, as an `IDFON-LIVE/1` start's `levels=` line has it.
    pub fn line(self) -> String {
        format!("{}-{}", self.speaks, self.least)
    }

    /// Reads [`Levels::line`]. `None`: not levels, which reads as fitting.
    pub fn read(line: &str) -> Option<Self> {
        let (speaks, least) = line.split_once('-')?;
        Self {
            speaks: speaks.parse().ok()?,
            least: least.parse().ok()?,
        }
        .checked()
    }

    fn checked(self) -> Option<Self> {
        (self.least <= self.speaks).then_some(self)
    }

    /// Who has to update before this side and `theirs` can talk; `None`: the
    /// two fit.
    pub fn behind(self, theirs: Self) -> Option<Behind> {
        if self.speaks < theirs.least {
            Some(Behind::Us)
        } else if theirs.speaks < self.least {
            Some(Behind::Them)
        } else {
            None
        }
    }

    /// Who has to update when something went unread although the levels may
    /// fit: whoever speaks less. `None`: both speak the same, so an update
    /// wouldn't help.
    pub fn behind_when_unread(self, theirs: Self) -> Option<Behind> {
        self.behind(theirs).or_else(|| match self.speaks.cmp(&theirs.speaks) {
            std::cmp::Ordering::Less => Some(Behind::Us),
            std::cmp::Ordering::Greater => Some(Behind::Them),
            std::cmp::Ordering::Equal => None,
        })
    }
}

/// Levels on an envelope or an ack: anything unreadable is left out, and the
/// message read as if it named none.
pub(crate) fn lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Levels>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| Levels::deserialize(value).ok()?.checked()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn levels(speaks: u32, least: u32) -> Levels {
        Levels { speaks, least }
    }

    #[test]
    fn the_side_below_the_others_least_is_behind() {
        assert_eq!(levels(1, 1).behind(levels(3, 2)), Some(Behind::Us));
        assert_eq!(levels(3, 2).behind(levels(1, 1)), Some(Behind::Them));
        // One release apart: the newer one still speaks the older's level.
        assert_eq!(levels(1, 1).behind(levels(2, 1)), None);
        assert_eq!(levels(2, 1).behind(levels(1, 1)), None);
    }

    #[test]
    fn what_goes_unread_blames_whoever_speaks_less() {
        assert_eq!(levels(1, 1).behind_when_unread(levels(2, 1)), Some(Behind::Us));
        assert_eq!(levels(2, 1).behind_when_unread(levels(1, 1)), Some(Behind::Them));
        assert_eq!(levels(2, 1).behind_when_unread(levels(2, 2)), None);
    }

    #[test]
    fn only_levels_read_as_levels() {
        assert_eq!(Levels::read("2-1"), Some(levels(2, 1)));
        for not in ["", "1", "1-", "-1", "1-2", "a-b", "1-1-1", "99999999999-1", "1 - 1"] {
            assert_eq!(Levels::read(not), None, "{not}");
        }
    }
}

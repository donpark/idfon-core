//! idfon's relays as a running process knows them: the ones built in
//! ([`IDFON_RELAYS`]) and the ones looked up since.
//!
//! An endpoint never contacts a relay outside its map
//! (`Builder::relay_map_only`), so a relay a build doesn't list strands
//! whoever settles on it from the builds that don't know it. The list is
//! therefore also in DNS, beside the feature switches ([`crate::switches`]):
//! `relays=icn,ewr,…` names regions, and `icn` can only mean
//! `https://icn.relay.idfon.net`. DNS answers aren't signed, but a forged one
//! can't name someone else's server: the relay must still show a certificate
//! for our name.
//!
//! Every endpoint whose relay setting is `idfon` ([`crate::relay::IDFON`])
//! shares one [`RelayMap`]. A looked-up relay is added to it, so endpoints
//! already running may use it from then on, and probe it as a home at their
//! next net report. Nothing is taken out while the process runs: a region the
//! record no longer names is forgotten at the next start, a built-in one never.
//!
//! The last answer is kept in a file ([`keep_in`]) and never expires. No
//! answer means no change here, where for the HEVC switch it means off.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use iroh::{RelayConfig, RelayMap, RelayUrl};

use crate::affinity::IDFON_RELAYS;

/// The most relays an endpoint uses, the built-in ones included: a first dial
/// connects to every one (docs/relay-config.md, "Several relays").
pub const MAX_RELAYS: usize = 8;

/// The map shared by every endpoint that uses idfon's relays.
pub fn map() -> RelayMap {
    list().map.clone()
}

/// Uses the regions the last run saved in `file`, and saves new answers
/// there. Call before binding endpoints.
pub fn keep_in(file: PathBuf) {
    list().keep_in(file);
}

/// A lookup answered with `regions` (from [`parse`]).
pub(crate) fn answered(regions: Vec<String>) {
    list().answered(regions);
}

/// The regions in a `relays=` value: comma-separated ids, 2 to 10 lowercase
/// letters and digits starting with a letter (idfon-edge's scripts use the
/// same rule). Anything else in it is skipped. `None` when none is left.
pub(crate) fn parse(value: &str) -> Option<Vec<String>> {
    let mut regions: Vec<String> = Vec::new();
    for region in value.split(',').map(str::trim) {
        if is_region(region) && !regions.iter().any(|known| known == region) {
            regions.push(region.to_owned());
        }
    }
    regions.truncate(MAX_RELAYS);
    (!regions.is_empty()).then_some(regions)
}

fn is_region(id: &str) -> bool {
    (2..=10).contains(&id.len())
        && id.starts_with(|first: char| first.is_ascii_lowercase())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn url_of(region: &str) -> RelayUrl {
    format!("https://{region}.relay.idfon.net")
        .parse()
        .expect("a region id makes a valid URL")
}

// carried-state: scope=build+cache, ends=the built-in relays are the build's; looked-up ones are
// replaced by the next answer in the file, and dropped from the map with the process
static LIST: LazyLock<Mutex<List>> = LazyLock::new(|| Mutex::new(List::built_in()));

fn list() -> MutexGuard<'static, List> {
    LIST.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct List {
    map: RelayMap,
    /// The regions of the last answer, or the ones the last run saved.
    regions: Vec<String>,
    /// Where they are saved, once [`keep_in`] said.
    file: Option<PathBuf>,
}

impl List {
    fn built_in() -> Self {
        let relays = IDFON_RELAYS
            .iter()
            .map(|url| url.parse::<RelayUrl>().expect("valid relay URL"));
        Self {
            map: relays.collect(),
            regions: Vec::new(),
            file: None,
        }
    }

    fn keep_in(&mut self, file: PathBuf) {
        self.file = Some(file.clone());
        if !self.regions.is_empty() {
            // An answer came first: newer than the file.
            return self.save();
        }
        let saved = std::fs::read_to_string(file).unwrap_or_default();
        if let Some(regions) = parse(&saved) {
            self.add(&regions);
            self.regions = regions;
        }
    }

    fn answered(&mut self, regions: Vec<String>) {
        self.add(&regions);
        if self.regions != regions {
            self.regions = regions;
            self.save();
        }
    }

    fn add(&mut self, regions: &[String]) {
        for url in regions.iter().map(|region| url_of(region)) {
            if self.map.contains(&url) {
                continue;
            }
            if self.map.len() >= MAX_RELAYS {
                tracing::warn!(target: "idfon.relay", %url, "not used: {MAX_RELAYS} relays already");
                continue;
            }
            tracing::info!(target: "idfon.relay", %url, "relay added");
            self.map.insert(url.clone(), Arc::new(RelayConfig::from(url)));
        }
    }

    /// Whole or not at all: a file cut short would read as fewer relays. A
    /// failure costs the next start one lookup.
    fn save(&self) {
        let Some(file) = &self.file else { return };
        let temp = file.with_extension("tmp");
        let written = std::fs::write(&temp, self.regions.join(",")).and_then(|()| std::fs::rename(&temp, file));
        if let Err(error) = written {
            tracing::warn!(target: "idfon.relay", %error, "relay list not saved");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regions(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// A file of its own in a new directory.
    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("idfon-relay-list-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("relays")
    }

    fn knows(list: &List, region: &str) -> bool {
        list.map.contains(&url_of(region))
    }

    /// DNS isn't signed: whatever an answer says, it can only name a host
    /// right under relay.idfon.net.
    #[test]
    fn an_answer_names_only_our_own_hosts() {
        assert_eq!(parse("icn, ewr,sjc,icn"), Some(regions(&["icn", "ewr", "sjc"])));
        assert_eq!(url_of("sjc").as_str(), "https://sjc.relay.idfon.net/");
        for forged in [
            "",
            " , ",
            "a",
            "1cn",
            "ICN",
            "abcdefghijk",
            "evil.example/x",
            "evil.example#",
            "user@evil",
            "a:1",
            "a-b",
            "é1",
        ] {
            assert_eq!(parse(forged), None, "{forged:?}");
        }
        assert_eq!(
            parse("evil.example/,sjc"),
            Some(regions(&["sjc"])),
            "the rest still counts"
        );
    }

    #[test]
    fn an_answer_never_takes_a_built_in_relay_away() {
        let mut list = List::built_in();
        list.answered(regions(&["sjc"]));
        assert!(knows(&list, "sjc") && knows(&list, "icn") && knows(&list, "ewr"));
        assert_eq!(list.map.len(), IDFON_RELAYS.len() + 1);
    }

    #[test]
    fn the_next_run_knows_the_last_answer_and_only_that() {
        let file = file("next-run");
        let mut first = List::built_in();
        first.keep_in(file.clone());
        first.answered(regions(&["icn", "ewr", "sjc", "fra"]));
        first.answered(regions(&["icn", "ewr", "fra"]));
        assert!(knows(&first, "sjc"), "nothing goes while the process runs");

        let mut second = List::built_in();
        second.keep_in(file.clone());
        assert!(knows(&second, "fra"));
        assert!(!knows(&second, "sjc"));

        // A damaged file reads as no answer.
        std::fs::write(&file, b"\xff\xfe\0").unwrap();
        let mut third = List::built_in();
        third.keep_in(file.clone());
        assert_eq!(third.map, List::built_in().map);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_answer_that_came_before_the_file_wins_over_it() {
        let file = file("answer-first");
        std::fs::write(&file, "old").unwrap();
        let mut list = List::built_in();
        list.answered(regions(&["sjc"]));
        list.keep_in(file.clone());
        assert!(!knows(&list, "old"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "sjc");
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    /// Answers that keep changing can't grow the map: every dial would try
    /// every relay in it.
    #[test]
    fn the_map_stays_small() {
        let mut list = List::built_in();
        for round in 0..5 {
            list.answered((0..MAX_RELAYS).map(|i| format!("r{round}{i}")).collect());
        }
        assert_eq!(list.map.len(), MAX_RELAYS);
        assert!(knows(&list, "icn"));
    }
}

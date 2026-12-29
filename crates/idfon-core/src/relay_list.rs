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
//! next net report. A region the record no longer names stays in the map while
//! the process runs, unless a named one needs its place, and is forgotten at
//! the next start; a built-in one never is.
//!
//! The last answer is kept in a file ([`keep_in`]) and never expires. No
//! answer means no change here, where for the HEVC switch it means off. A
//! record without `relays=` is an answer: it names no region.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use iroh::{RelayConfig, RelayMap, RelayUrl};

use crate::affinity::IDFON_RELAYS;

/// The most relays an endpoint uses, the built-in ones included. iroh asks only
/// the first five of a map, in URL order, for the endpoint's public address
/// (`MAX_RELAYS` in its net_report.rs). With more, relays that don't answer
/// can take all five places: the endpoint then learns no public address and
/// starts 3 s late, and a forged DNS answer is enough to do it.
pub const MAX_RELAYS: usize = 5;

const _: () = assert!(IDFON_RELAYS.len() <= MAX_RELAYS);

/// The map shared by every endpoint that uses idfon's relays.
pub fn map() -> RelayMap {
    list().map.clone()
}

/// Uses the regions the last run saved in `file`, and saves new answers
/// there. Call before binding endpoints.
pub fn keep_in(file: PathBuf) {
    list().keep_in(file);
}

/// A lookup answered with `regions` (from [`parse`]), or with none.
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

fn built_in_urls() -> impl Iterator<Item = RelayUrl> {
    IDFON_RELAYS.iter().map(|url| url.parse().expect("valid relay URL"))
}

struct List {
    map: RelayMap,
    /// The regions of the last answer, or the ones the last run saved; `None`
    /// before either.
    regions: Option<Vec<String>>,
    /// Where they are saved, once [`keep_in`] said.
    file: Option<PathBuf>,
}

impl List {
    fn built_in() -> Self {
        Self {
            map: built_in_urls().collect(),
            regions: None,
            file: None,
        }
    }

    fn keep_in(&mut self, file: PathBuf) {
        self.file = Some(file.clone());
        if self.regions.is_some() {
            // An answer came first: newer than the file.
            return self.save();
        }
        let saved = std::fs::read_to_string(file).unwrap_or_default();
        if let Some(regions) = parse(&saved) {
            self.add(&regions);
            self.regions = Some(regions);
        }
    }

    fn answered(&mut self, regions: Vec<String>) {
        self.add(&regions);
        if self.regions.as_ref() != Some(&regions) {
            self.regions = Some(regions);
            self.save();
        }
    }

    fn add(&mut self, regions: &[String]) {
        for url in regions.iter().map(|region| url_of(region)) {
            if self.map.contains(&url) {
                continue;
            }
            if self.map.len() >= MAX_RELAYS && !self.make_room(regions) {
                tracing::warn!(target: "idfon.relay", %url, "not used: {MAX_RELAYS} relays already");
                continue;
            }
            tracing::info!(target: "idfon.relay", %url, "relay added");
            self.map.insert(url.clone(), Arc::new(RelayConfig::from(url)));
        }
    }

    /// Drops a looked-up relay that neither the new answer, `named`, nor the
    /// one before it names. Not after a single answer: that one could be
    /// forged, and an endpoint homed on the relay loses it (it moves at its
    /// next net reports, 44 s measured).
    fn make_room(&self, named: &[String]) -> bool {
        let answers = named.iter().chain(self.regions.iter().flatten());
        let keep: Vec<RelayUrl> = built_in_urls().chain(answers.map(|region| url_of(region))).collect();
        let Some(url) = self.map.urls::<Vec<_>>().into_iter().find(|url| !keep.contains(url)) else {
            return false;
        };
        tracing::info!(target: "idfon.relay", %url, "relay dropped, for one now named");
        self.map.remove(&url).is_some()
    }

    /// Whole or not at all: a file cut short would read as fewer relays. A
    /// failure costs the next start one lookup.
    fn save(&self) {
        let Some(file) = &self.file else { return };
        let temp = file.with_extension("tmp");
        let regions = self.regions.as_deref().unwrap_or_default().join(",");
        let written = std::fs::write(&temp, regions).and_then(|()| std::fs::rename(&temp, file));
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

    /// Regions that went (forged once, or retired) make room for a real one, but
    /// a single answer, which could be the forged one, drops nothing.
    #[test]
    fn a_full_list_makes_room_for_a_region_the_answers_keep_naming() {
        let mut list = List::built_in();
        list.answered(regions(&["sjc"]));
        list.answered(regions(&["aa", "ab"]));
        assert!(knows(&list, "sjc") && knows(&list, "aa") && !knows(&list, "ab"));

        let real = regions(&["icn", "ewr", "sjc", "fra"]);
        list.answered(real.clone());
        assert!(knows(&list, "aa") && !knows(&list, "fra"), "one answer is not enough");
        list.answered(real);
        assert!(knows(&list, "sjc") && knows(&list, "fra") && !knows(&list, "aa"));
        assert!(built_in_urls().all(|url| list.map.contains(&url)));
    }

    /// The file counts as the answer before the first one, also when the daemon
    /// starts again in the same process: what a forged answer left there gives
    /// way at the second real one, and a real list outlives one forged answer.
    #[test]
    fn a_full_saved_list_makes_room_at_the_second_answer() {
        let file = file("saved-list");
        std::fs::write(&file, "aa,ab").unwrap();
        let mut list = List::built_in();
        list.keep_in(file.clone());
        assert_eq!(list.map.len(), MAX_RELAYS);

        list.answered(regions(&["sjc"]));
        list.keep_in(file.clone());
        assert!(!knows(&list, "sjc"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "sjc", "for the next start");
        list.answered(regions(&["sjc"]));
        assert!(knows(&list, "sjc"));
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    /// Answers that keep changing can't grow the map past what iroh probes.
    #[test]
    fn the_map_stays_small() {
        let mut list = List::built_in();
        for round in 0..5 {
            list.answered((0..MAX_RELAYS).map(|i| format!("r{round}{i}")).collect());
            assert_eq!(list.map.len(), MAX_RELAYS);
        }
        assert!(built_in_urls().all(|url| list.map.contains(&url)));
    }
}

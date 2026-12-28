//! Which audio rendition a subscriber plays, when a publisher offers several (moq-media
//! `AudioPublisher::set_renditions`: the same audio as, say, LiquidCodec and Opus).
//!
//! Like the video ladder, the choice is the subscriber's:
//! 1. the **preferred** codec — the one the call's invite names (`audio_codec=`), i.e. what the caller
//!    chose — when this side can decode it;
//! 2. otherwise the first rendition this side can decode (LiquidCodec only once its implementation is
//!    registered, so a call starts on Opus and moves to LiquidCodec when it is ready);
//! 3. under a **constrained** network (sustained loss on the incoming audio, or a low delivery
//!    rate), the cheapest decodable rendition, until the network has been good for a while: longer
//!    each time the way back failed again soon.
//!
//! Loss is the incoming audio's own ([`IncomingLoss`]): the packets its decoder had to rebuild or
//! conceal. The connection's loss counts would not do: they count this side's own packets, so the
//! subscriber's uplink (its acknowledgements, and its own audio and video in a call) and not the
//! audio it plays, and the link sampler's also count packets declared lost that arrived after all
//! (3.5% read for 0.2% on a 2026-12-13 call).
//!
//! "Can decode" is the caller's answer: a leg whose LiquidCodec has failed a few times stops counting
//! it (`LegRetry::can_decode` in `media.rs`), so the leg plays Opus instead of retrying a decoder
//! that does not work. A LiquidCodec rendition decodes here only when it names the model this side
//! loaded ([`decodable`]): the catalog's codec says only `liquid`, and two phones on different model
//! packs would otherwise decode each other's packets with the wrong model.
//!
//! Pure policy, no I/O: the decode loop feeds it the catalog and network samples and acts on the answer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One audio rendition as the catalog describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rendition {
    pub name: String,
    pub codec: String,
    /// Bits per second, when the catalog says.
    pub bitrate: Option<u64>,
    /// The LiquidCodec model the publisher encodes with ([`liquid_model`]); `None` for another
    /// codec, or a publisher that names none (a build before models were named, or a shell that
    /// did not name its model).
    pub model: Option<String>,
}

/// The LiquidCodec model a call rendition's track name carries: `{index}.liquid.{model}`
/// (`1.liquid.pack-3`). The catalog entry's own fields are moq-audio's encoder's to fill, so the
/// model rides in the name, which subscribers before it read only for the index; they still
/// subscribe and decode as before. `None` for `{index}.liquid`, a publisher that names no model.
pub(crate) fn liquid_model(name: &str) -> Option<&str> {
    let (_, codec_and_model) = name.split_once('.')?;
    codec_and_model
        .strip_prefix("liquid.")
        .filter(|model| !model.is_empty())
}

/// The track name of a call's LiquidCodec rendition at `index`, naming `model` when the shell named one.
pub(crate) fn liquid_name(index: usize, model: Option<&str>) -> String {
    match model {
        Some(model) => format!("{index}.liquid.{model}"),
        None => format!("{index}.liquid"),
    }
}

/// Whether a LiquidCodec rendition encoded with `theirs` decodes with `ours`: the same model, or
/// neither side naming one (two builds before models were named, which can't tell). One side naming
/// a model and the other none is a mismatch: the side that names none may run any pack.
pub(crate) fn same_model(theirs: Option<&str>, ours: Option<&str>) -> bool {
    theirs == ours
}

/// Sorts catalog renditions back into the publisher's order.
///
/// The catalog keys renditions by track name in a map, which loses the publisher's order; call
/// renditions are named `{index}.{codec}` (`0.opus`, `1.liquid`), so the index prefix restores it.
/// Names without a numeric prefix (a publisher that names tracks after the codec) sort after the
/// indexed ones, by name.
pub(crate) fn in_publisher_order(mut renditions: Vec<Rendition>) -> Vec<Rendition> {
    fn index(name: &str) -> Option<u32> {
        name.split_once('.').and_then(|(index, _)| index.parse().ok())
    }
    renditions.sort_by(|a, b| {
        (index(&a.name).is_none(), index(&a.name), &a.name).cmp(&(index(&b.name).is_none(), index(&b.name), &b.name))
    });
    renditions
}

/// Why [`Policy::choose_with_reason`] picked a rendition, for the call log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The network is constrained: the cheapest decodable rendition.
    Constrained,
    /// The invite's codec, decodable here.
    Preferred,
    /// The publisher's first decodable rendition.
    First,
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Constrained => "constrained",
            Self::Preferred => "preferred",
            Self::First => "first",
        })
    }
}

/// Whether this side can decode `rendition` right now: LiquidCodec only with an implementation
/// registered and the publisher's model the one it loaded ([`same_model`]).
pub(crate) fn decodable(rendition: &Rendition) -> bool {
    match rendition.codec.as_str() {
        "liquid" => {
            moq_audio::external::liquid_available()
                && same_model(rendition.model.as_deref(), crate::liquid::model().as_deref())
        }
        "opus" | "pcm" => true,
        _ => false,
    }
}

/// The share of the incoming audio's packets that its decoder made up, read over a window.
///
/// Counts come from the playing consumer (moq-audio `Consumer::stats().decoded` and `losses()`):
/// packets decoded, and packets rebuilt from redundancy or concealed. A packet that missed its
/// decode wait counts as made up, as the listener heard it. A hole too long to bridge counts only
/// for the packets concealed at its start: the consumer counts such holes, not their packets, and
/// on an older wire a talker's pause can read as one.
#[derive(Debug, Default)]
pub(crate) struct IncomingLoss {
    /// (when, decoded, made up): the consumer's running counts, oldest first.
    readings: VecDeque<(Instant, u64, u64)>,
}

impl IncomingLoss {
    /// The span loss is read over.
    const WINDOW: Duration = Duration::from_secs(2);
    /// The fewest packets a window needs for a loss rate: 0.4 s of 20 ms Opus. Fewer (a pause, or
    /// 80 ms LiquidCodec packets) read as no loss.
    const MIN_PACKETS: u64 = 20;

    /// Folds in the consumer's running counts at `now`: packets `decoded`, and packets `made_up`
    /// (rebuilt or concealed). Returns the share made up over the last [`WINDOW`](Self::WINDOW):
    /// zero until a window holds [`MIN_PACKETS`](Self::MIN_PACKETS).
    pub fn read(&mut self, now: Instant, decoded: u64, made_up: u64) -> f64 {
        // Counts that went back belong to a new consumer: start over.
        if self
            .readings
            .back()
            .is_some_and(|&(_, last_decoded, last_made_up)| decoded < last_decoded || made_up < last_made_up)
        {
            self.readings.clear();
        }
        self.readings.push_back((now, decoded, made_up));
        // Keep the newest reading at least a window old, and what follows.
        while self
            .readings
            .get(1)
            .is_some_and(|next| now.saturating_duration_since(next.0) >= Self::WINDOW)
        {
            self.readings.pop_front();
        }
        let Some(&(at, base_decoded, base_made_up)) = self.readings.front() else {
            return 0.0;
        };
        let made_up = made_up - base_made_up;
        let packets = decoded - base_decoded + made_up;
        if now.saturating_duration_since(at) < Self::WINDOW || packets < Self::MIN_PACKETS {
            return 0.0;
        }
        made_up as f64 / packets as f64
    }

    /// Starts over, for a consumer whose counts begin again at zero.
    pub fn reset(&mut self) {
        self.readings.clear();
    }
}

/// Network constraint with hysteresis: down after two bad samples in a row, back up only after
/// `RECOVER` of good ones, so a flapping link does not flip codecs.
///
/// A link that carries the cheap rendition well may still be too weak for the other: its samples
/// are good because of the switch. Only going back tells, and costs dropouts when it is wrong, so
/// each return that fails within `RELAPSE` doubles the wait before the next, up to `RECOVER_MAX`.
#[derive(Debug)]
pub(crate) struct Policy {
    bad_streak: u32,
    constrained_since: Option<Instant>,
    good_since: Option<Instant>,
    /// The good samples this constrained stretch needs before it ends.
    recover: Duration,
    /// When the last constrained stretch ended.
    recovered_at: Option<Instant>,
}

impl Policy {
    /// Incoming audio loss ([`IncomingLoss`]) above this is constrained.
    const LOSS: f64 = 0.05;
    /// A delivery-rate estimate below this (bits/s) is constrained.
    const DELIVERY_BPS: u64 = 64_000;
    /// Good samples needed before leaving the constrained state, the first time.
    const RECOVER: Duration = Duration::from_secs(10);
    /// The most that wait grows to.
    const RECOVER_MAX: Duration = Duration::from_secs(80);
    /// Constrained again this soon after leaving: the link was not good enough to leave.
    const RELAPSE: Duration = Duration::from_secs(60);

    pub fn new() -> Self {
        Self {
            bad_streak: 0,
            constrained_since: None,
            good_since: None,
            recover: Self::RECOVER,
            recovered_at: None,
        }
    }

    /// Feed one network sample: `loss`, the incoming audio's ([`IncomingLoss`]), as a fraction,
    /// and `delivery_bps`, the estimate of what the path delivers to this side, when there is one.
    pub fn sample(&mut self, now: Instant, loss: f64, delivery_bps: Option<u64>) {
        let bad = loss > Self::LOSS || delivery_bps.is_some_and(|bps| bps > 0 && bps < Self::DELIVERY_BPS);
        if bad {
            self.good_since = None;
            self.bad_streak += 1;
            if self.bad_streak >= 2 && self.constrained_since.is_none() {
                self.constrained_since = Some(now);
                let relapsed = self
                    .recovered_at
                    .is_some_and(|at| now.duration_since(at) < Self::RELAPSE);
                self.recover = if relapsed {
                    (self.recover * 2).min(Self::RECOVER_MAX)
                } else {
                    Self::RECOVER
                };
            }
        } else {
            self.bad_streak = 0;
            let good_since = *self.good_since.get_or_insert(now);
            if self.constrained_since.is_some() && now.duration_since(good_since) >= self.recover {
                self.constrained_since = None;
                self.recovered_at = Some(now);
            }
        }
    }

    pub fn constrained(&self) -> bool {
        self.constrained_since.is_some()
    }

    /// The rendition to play: see the module docs. `None` when nothing is decodable.
    pub fn choose<'a>(
        &self,
        renditions: &'a [Rendition],
        preferred: Option<&str>,
        can_decode: impl Fn(&Rendition) -> bool,
    ) -> Option<&'a Rendition> {
        self.choose_with_reason(renditions, preferred, can_decode)
            .map(|(rendition, _)| rendition)
    }

    /// As [`choose`](Self::choose), also saying why. `renditions` must be in publisher order
    /// ([`in_publisher_order`]).
    pub fn choose_with_reason<'a>(
        &self,
        renditions: &'a [Rendition],
        preferred: Option<&str>,
        can_decode: impl Fn(&Rendition) -> bool,
    ) -> Option<(&'a Rendition, Reason)> {
        let usable: Vec<&Rendition> = renditions.iter().filter(|r| can_decode(r)).collect();
        if self.constrained() {
            return usable
                .iter()
                .copied()
                .min_by_key(|r| r.bitrate.unwrap_or(u64::MAX))
                .map(|r| (r, Reason::Constrained));
        }
        preferred
            .and_then(|codec| usable.iter().copied().find(|r| r.codec == codec))
            .map(|r| (r, Reason::Preferred))
            .or_else(|| usable.first().copied().map(|r| (r, Reason::First)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &str, codec: &str, bitrate: u64) -> Rendition {
        Rendition {
            name: name.into(),
            codec: codec.into(),
            bitrate: Some(bitrate),
            model: liquid_model(name).map(str::to_owned),
        }
    }

    fn ladder() -> Vec<Rendition> {
        vec![r("0.opus", "opus", 32_000), r("1.liquid", "liquid", 6_800)]
    }

    #[test]
    fn follows_the_preference_when_decodable() {
        let p = Policy::new();
        assert_eq!(p.choose(&ladder(), Some("liquid"), |_| true).unwrap().codec, "liquid");
        assert_eq!(p.choose(&ladder(), Some("opus"), |_| true).unwrap().codec, "opus");
    }

    #[test]
    fn falls_back_until_the_preferred_codec_can_decode() {
        let p = Policy::new();
        let no_liquid = |r: &Rendition| r.codec != "liquid";
        assert_eq!(p.choose(&ladder(), Some("liquid"), no_liquid).unwrap().codec, "opus");
        assert!(p
            .choose(&[r("0.liquid", "liquid", 6_800)], Some("liquid"), no_liquid)
            .is_none());
    }

    #[test]
    fn a_constrained_network_takes_the_cheapest_and_recovers_with_hysteresis() {
        let mut p = Policy::new();
        let t0 = Instant::now();
        p.sample(t0, 0.10, None);
        assert!(!p.constrained(), "one bad sample is not enough");
        p.sample(t0 + Duration::from_millis(500), 0.0, Some(40_000));
        assert!(p.constrained());
        assert_eq!(p.choose(&ladder(), Some("opus"), |_| true).unwrap().codec, "liquid");
        p.sample(t0 + Duration::from_secs(1), 0.0, Some(2_000_000));
        p.sample(t0 + Duration::from_secs(6), 0.0, Some(2_000_000));
        assert!(p.constrained(), "recovery needs 10 s of good samples");
        p.sample(t0 + Duration::from_secs(12), 0.0, Some(2_000_000));
        assert!(!p.constrained());
        assert_eq!(p.choose(&ladder(), Some("opus"), |_| true).unwrap().codec, "opus");
    }

    /// A link that is good only while the cheap rendition plays: each return that fails soon doubles
    /// the wait before the next. A link that then held for long starts over.
    #[test]
    fn a_return_that_fails_again_soon_waits_longer_for_the_next() {
        let mut p = Policy::new();
        let mut t = Instant::now();
        // Bad for a second, then good: how long until it leaves the constrained state.
        let stretch = |p: &mut Policy, t: &mut Instant| {
            for _ in 0..2 {
                *t += Duration::from_millis(500);
                p.sample(*t, 0.10, None);
            }
            assert!(p.constrained());
            *t += Duration::from_millis(500);
            let good = *t;
            p.sample(*t, 0.0, None);
            while p.constrained() {
                *t += Duration::from_millis(500);
                p.sample(*t, 0.0, None);
            }
            t.duration_since(good).as_secs()
        };
        let waits: Vec<u64> = (0..5).map(|_| stretch(&mut p, &mut t)).collect();
        assert_eq!(waits, [10, 20, 40, 80, 80]);
        t += Policy::RELAPSE;
        assert_eq!(stretch(&mut p, &mut t), 10, "the link held: a new weak spell");
    }

    /// Feeds `loss` 500 ms readings of 20 ms Opus (25 packets each) with `made_up` of them made
    /// up, from running counts `(decoded, made_up)`; returns the last share and the counts.
    fn feed(loss: &mut IncomingLoss, t: &mut Instant, counts: &mut (u64, u64), made_up: u64, n: u32) -> f64 {
        let mut share = 0.0;
        for _ in 0..n {
            *t += Duration::from_millis(500);
            counts.0 += 25 - made_up;
            counts.1 += made_up;
            share = loss.read(*t, counts.0, counts.1);
        }
        share
    }

    #[test]
    fn incoming_loss_is_the_share_made_up_over_a_full_window() {
        let mut loss = IncomingLoss::default();
        let mut t = Instant::now();
        let mut counts = (0, 0);
        assert_eq!(loss.read(t, 0, 0), 0.0);
        // Under a full window: no reading yet, however lossy.
        assert_eq!(feed(&mut loss, &mut t, &mut counts, 5, 3), 0.0);
        // A full window of 1 in 5 made up.
        assert!((feed(&mut loss, &mut t, &mut counts, 5, 1) - 0.2).abs() < 1e-9);
        // Clean readings push the loss out of the window.
        assert!(feed(&mut loss, &mut t, &mut counts, 0, 2) > 0.0);
        assert_eq!(feed(&mut loss, &mut t, &mut counts, 0, 2), 0.0);
    }

    #[test]
    fn incoming_loss_needs_enough_packets_and_starts_over_on_a_new_consumer() {
        let mut loss = IncomingLoss::default();
        let t0 = Instant::now();
        // A talker's pause: 2 s with a few packets, all made up, is no reading.
        loss.read(t0, 100, 0);
        assert_eq!(loss.read(t0 + Duration::from_secs(2), 102, 5), 0.0);
        // A new consumer's counts start at zero: no negative span, a fresh window.
        assert_eq!(loss.read(t0 + Duration::from_millis(2_500), 3, 1), 0.0);
        assert_eq!(loss.read(t0 + Duration::from_millis(4_500), 83, 21), 0.2);
        // An explicit reset also waits for a full window.
        loss.reset();
        assert_eq!(loss.read(t0 + Duration::from_secs(5), 200, 50), 0.0);
        assert_eq!(loss.read(t0 + Duration::from_secs(6), 220, 50), 0.0);
    }

    #[test]
    fn incoming_loss_over_the_bar_constrains_the_policy() {
        let mut loss = IncomingLoss::default();
        let mut policy = Policy::new();
        let mut t = Instant::now();
        let mut counts = (0, 0);
        // 2 in 25 made up (8%) for 3 s: constrained once a full window reads it twice.
        for _ in 0..6 {
            let share = feed(&mut loss, &mut t, &mut counts, 2, 1);
            policy.sample(t, share, Some(2_000_000));
        }
        assert!(policy.constrained());
        // 1 in 25 (4%) is under the bar: back after 10 s of it.
        for _ in 0..24 {
            let share = feed(&mut loss, &mut t, &mut counts, 1, 1);
            policy.sample(t, share, Some(2_000_000));
        }
        assert!(!policy.constrained());
    }

    #[test]
    fn publisher_order_survives_the_catalog_map() {
        // A catalog map iterates by name: "liquid" before "opus". The index prefix restores the
        // publisher's order, so with no preference the publisher's first codec plays.
        let from_map = vec![r("1.liquid", "liquid", 6_800), r("0.opus", "opus", 32_000)];
        let ordered = in_publisher_order(from_map);
        assert_eq!(ordered[0].name, "0.opus");
        let p = Policy::new();
        let (chosen, reason) = p.choose_with_reason(&ordered, None, |_| true).unwrap();
        assert_eq!((chosen.codec.as_str(), reason), ("opus", Reason::First));
        let (chosen, reason) = p.choose_with_reason(&ordered, Some("liquid"), |_| true).unwrap();
        assert_eq!((chosen.codec.as_str(), reason), ("liquid", Reason::Preferred));
    }

    #[test]
    fn a_liquid_track_name_carries_the_model() {
        assert_eq!(liquid_name(1, Some("pack-3")), "1.liquid.pack-3");
        assert_eq!(liquid_name(0, None), "0.liquid");
        assert_eq!(liquid_model("1.liquid.pack-3"), Some("pack-3"));
        assert_eq!(liquid_model("1.liquid.2026.12.01"), Some("2026.12.01"));
        assert_eq!(liquid_model("1.liquid"), None);
        assert_eq!(liquid_model("1.liquid."), None);
        assert_eq!(liquid_model("0.opus"), None);
        assert_eq!(liquid_model("liquid"), None);
        // A subscriber before models were named reads only the index.
        let ordered = in_publisher_order(vec![r("1.liquid.pack-3", "liquid", 6_800), r("0.opus", "opus", 32_000)]);
        assert_eq!(ordered[1].name, "1.liquid.pack-3");
    }

    /// LiquidCodec plays only between the same model: on another, or when one side names none, the
    /// subscriber takes Opus; two sides that name none (builds before models were named) keep
    /// LiquidCodec, as they did.
    #[test]
    fn liquid_plays_only_from_the_same_model() {
        assert!(same_model(Some("pack-3"), Some("pack-3")));
        assert!(same_model(None, None));
        assert!(!same_model(Some("pack-3"), Some("pack-4")));
        assert!(!same_model(None, Some("pack-3")));
        assert!(!same_model(Some("pack-3"), None));
        let p = Policy::new();
        let ladder = vec![r("0.liquid.pack-3", "liquid", 6_800), r("1.opus", "opus", 32_000)];
        let ours = |model: Option<&'static str>| {
            move |r: &Rendition| r.codec != "liquid" || same_model(r.model.as_deref(), model)
        };
        let chosen = |model| p.choose(&ladder, Some("liquid"), ours(model)).unwrap().codec.clone();
        assert_eq!(chosen(Some("pack-3")), "liquid");
        assert_eq!(chosen(Some("pack-4")), "opus");
        assert_eq!(chosen(None), "opus");
        let unnamed = vec![r("0.liquid", "liquid", 6_800), r("1.opus", "opus", 32_000)];
        assert_eq!(
            p.choose(&unnamed, Some("liquid"), ours(Some("pack-3"))).unwrap().codec,
            "opus"
        );
        assert_eq!(p.choose(&unnamed, Some("liquid"), ours(None)).unwrap().codec, "liquid");
    }

    #[test]
    fn indexed_names_sort_numerically_and_before_bare_names() {
        let ordered = in_publisher_order(vec![
            r("opus", "opus", 1),
            r("10.pcm", "pcm", 1),
            r("2.liquid", "liquid", 1),
            r("0.opus", "opus", 1),
        ]);
        let names: Vec<&str> = ordered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["0.opus", "2.liquid", "10.pcm", "opus"]);
    }
}

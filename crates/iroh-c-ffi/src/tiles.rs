//! A room's group call on this viewer: how many video tiles it may show,
//! and what each member's video is (idfon-home `docs/group-video-tiles.md`
//! §5.3, §5.6, §5.7).
//!
//! The app polls both with the levels, four times a second
//! (`media_live_member_video`, `media_live_tile_budget`); each poll reads
//! the legs and the member watches and moves the budget
//! ([`idfon_adapt::tile_budget::TileBudget`]):
//!
//! - the audio of every member whose audio flows running dry within
//!   [`DRY_TOGETHER`] is this viewer's downlink, and drops a tile at once.
//!   It takes two such members, or a call of one: a lone talker's dry
//!   spell could be either end's;
//! - every tile shown running late, skipping or stalling (no frame for
//!   [`STALL`] while its camera is on) is too, after a while; a lone tile's
//!   stall counts only in a call of one;
//! - one member's audio running dry, or one tile in trouble while another
//!   plays well, is that member's uplink: that member reads `paused` for
//!   [`PAUSED_FOR`] (the app shows "Video paused" in place), the budget
//!   does not drop, and no tile is added meanwhile.
//!
//! A member's video reads, in this order: what its publisher says of its
//! camera (`off` when it says nothing: an old build, or no track yet;
//! crate::camera), `relayed` while the path to it is our free relay
//! (decision 1: those members get the speaking line, not video), `paused`
//! for one member's trouble, else `on`.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use idfon_adapt::tile_budget::{TileBudget, MAX_TILES};
use iroh::EndpointId;
use safer_ffi::prelude::*;

use crate::camera::Camera;
use crate::media::{lookup, MediaCall};

/// Every member's audio running dry within this window is this viewer's
/// downlink.
const DRY_TOGETHER: Duration = Duration::from_secs(1);
/// One member's trouble reads `paused` this long after its last sign.
const PAUSED_FOR: Duration = Duration::from_secs(5);
/// A leg whose audio played within this flows.
const FLOWING: Duration = Duration::from_millis(1_500);
/// No frame this long on a tile whose camera is on is a stall.
const STALL: Duration = Duration::from_millis(500);
/// A stall counts as trouble this long; after it the watch is failing, and
/// the app shows "Video paused" while it retries.
const STALL_COUNTS: Duration = Duration::from_secs(10);

/// One call's tile state on this viewer.
pub(crate) struct Tiles(Mutex<Inner>);

struct Inner {
    budget: Option<TileBudget>,
    /// Each leg's dry count as last read, and when it last moved.
    dry: BTreeMap<EndpointId, (u64, Option<Instant>)>,
    /// When each member last showed trouble of its own.
    troubled_at: BTreeMap<EndpointId, Instant>,
}

impl Tiles {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Inner {
            budget: None,
            dry: BTreeMap::new(),
            troubled_at: BTreeMap::new(),
        }))
    }
}

/// A member's video as the app reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberVideo {
    On,
    Off,
    Paused,
    Relayed,
}

impl MemberVideo {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            MemberVideo::On => "on",
            MemberVideo::Off => "off",
            MemberVideo::Paused => "paused",
            MemberVideo::Relayed => "relayed",
        }
    }
}

/// What a member's video reads from its publisher's word, the path rule and
/// its own trouble (see the module docs for the order).
fn member_video(camera: Option<Camera>, relayed: bool, troubled: bool) -> MemberVideo {
    match camera {
        None | Some(Camera::Off) => MemberVideo::Off,
        Some(Camera::Paused) => MemberVideo::Paused,
        Some(Camera::On) if relayed => MemberVideo::Relayed,
        Some(Camera::On) if troubled => MemberVideo::Paused,
        Some(Camera::On) => MemberVideo::On,
    }
}

/// One look at `call`'s legs and watches at `now`: moves the budget, and
/// returns it with each member's video, keyed by the member's ticket.
pub(crate) fn poll(call: &MediaCall, now: Instant) -> (usize, Vec<(String, MemberVideo)>) {
    let legs = call.legs();
    let watches = call.video.member_watches();
    let mut inner = call.tiles.0.lock().unwrap_or_else(|poison| poison.into_inner());
    let inner = &mut *inner;
    let budget = inner.budget.get_or_insert_with(|| TileBudget::new(MAX_TILES, now));
    let mut changes = Vec::new();

    // Audio: one member's dry spell is theirs; everyone's is ours.
    inner.dry.retain(|peer, _| legs.iter().any(|(id, _)| id == peer));
    let mut moved = Vec::new();
    for (peer, leg) in &legs {
        let count = leg.audio_dry.load(Ordering::Relaxed);
        let entry = inner.dry.entry(*peer).or_insert((count, None));
        if entry.0 != count {
            *entry = (count, Some(now));
            moved.push(*peer);
        }
    }
    let dry_lately = |peer: &EndpointId| {
        inner
            .dry
            .get(peer)
            .and_then(|(_, at)| *at)
            .is_some_and(|at| now.saturating_duration_since(at) <= DRY_TOGETHER)
    };
    // A member whose audio flows, or just stopped flowing by running dry; a
    // muted or quiet member (a declared pause) neither anchors nor runs dry.
    let flowing: Vec<EndpointId> = legs
        .iter()
        .filter(|(peer, leg)| leg.clock.heard_within(FLOWING) || dry_lately(peer))
        .map(|(peer, _)| *peer)
        .collect();
    let all_dry = if legs.len() == 1 {
        true
    } else {
        flowing.len() >= 2 && flowing.iter().all(dry_lately)
    };
    if all_dry && !moved.is_empty() {
        changes.extend(budget.audio_dry_everywhere(now));
    } else {
        for peer in &moved {
            inner.troubled_at.insert(*peer, now);
        }
    }

    // Video: every tile in trouble is ours; one among good ones is theirs.
    // A tile whose camera is on and whose frames stopped stalls; it counts
    // while the stall is short of STALL_COUNTS.
    let camera_on = |peer: &EndpointId| {
        legs.iter()
            .find(|(id, _)| id == peer)
            .and_then(|(_, leg)| leg.camera.get())
            == Some(Camera::On)
    };
    let stalled = |watch: &crate::video::MemberWatch| {
        camera_on(&watch.peer)
            && watch
                .frame_age(now)
                .is_some_and(|age| age > STALL && age < STALL_COUNTS)
    };
    let showing: Vec<_> = watches
        .iter()
        .filter(|watch| !watch.relayed.load(Ordering::Relaxed) && (watch.showing() || stalled(watch)))
        .collect();
    let troubled: Vec<EndpointId> = showing
        .iter()
        .filter(|watch| {
            stalled(watch)
                || watch
                    .trouble
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .troubled(now)
        })
        .map(|watch| watch.peer)
        .collect();
    let lone_stall = showing.len() == 1 && legs.len() > 1 && stalled(showing[0]);
    let all_troubled = !showing.is_empty() && troubled.len() == showing.len() && !lone_stall;
    if !all_troubled {
        for peer in &troubled {
            inner.troubled_at.insert(*peer, now);
        }
    }
    let unclean = !inner.troubled_at.is_empty();
    changes.extend(budget.tick(now, showing.len(), all_troubled, unclean));
    for change in &changes {
        tracing::info!(
            target: "quality",
            call = call.id,
            from = change.from,
            to = change.to,
            reason = change.reason.as_str(),
            showing = showing.len(),
            "tile budget"
        );
        crate::health::note_tiles(call.id, change.from, change.to, change.reason.as_str(), showing.len());
    }
    let budget = budget.budget();

    inner
        .troubled_at
        .retain(|_, at| now.saturating_duration_since(*at) < PAUSED_FOR);
    let states = legs
        .iter()
        .map(|(peer, leg)| {
            let relayed = match watches.iter().find(|watch| watch.peer == *peer) {
                Some(watch) => watch.relayed.load(Ordering::Relaxed),
                None => leg
                    .conn
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .as_ref()
                    .is_some_and(|conn| crate::video::group_path(conn) == crate::video::GroupPath::FreeRelay),
            };
            let troubled = inner.troubled_at.contains_key(peer);
            (leg.ticket.clone(), member_video(leg.camera.get(), relayed, troubled))
        })
        .collect();
    (budget, states)
}

/// Each remote member's video in this group call, for choosing tiles: JSON
/// `{"<broadcast ticket>": "on" | "off" | "paused" | "relayed"}` (the ticket
/// the room roster carries). `on`: the camera is on and a watch may show it;
/// `off`: the camera is off, or the member said nothing of it; `paused`: on,
/// but held back by its sender or in trouble on its own link (show "Video
/// paused" in place); `relayed`: on, but the path to it is our free relay,
/// so no watch runs (show the speaking line). `{}` for an unknown call.
/// Cheap; poll it with the levels.
#[ffi_export]
pub fn media_live_member_video(call: u64) -> char_p::Box {
    let map: serde_json::Map<String, serde_json::Value> = match lookup(call) {
        Some(call) => poll(&call, Instant::now())
            .1
            .into_iter()
            .map(|(ticket, video)| (ticket, serde_json::Value::from(video.as_str())))
            .collect(),
        None => serde_json::Map::new(),
    };
    crate::util::c_text(serde_json::Value::Object(map).to_string())
}

/// How many remote video tiles this viewer may show now: 0 or 1
/// (`MAX_TILES`). It drops a tile
/// at a time when this viewer's downlink is in trouble (audio running dry
/// from every member, late video on every tile, or a link estimate short of
/// the tiles), and adds one back after 10 s clean. Audio is never touched.
/// 0 for an unknown call. Cheap; poll it with the levels.
#[ffi_export]
pub fn media_live_tile_budget(call: u64) -> u8 {
    lookup(call).map_or(0, |call| poll(&call, Instant::now()).0 as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_members_video_reads_its_word_then_the_path_then_its_trouble() {
        assert_eq!(member_video(None, false, false), MemberVideo::Off, "said nothing");
        assert_eq!(member_video(Some(Camera::Off), true, true), MemberVideo::Off);
        assert_eq!(member_video(Some(Camera::Paused), false, false), MemberVideo::Paused);
        assert_eq!(member_video(Some(Camera::On), true, true), MemberVideo::Relayed);
        assert_eq!(member_video(Some(Camera::On), false, true), MemberVideo::Paused);
        assert_eq!(member_video(Some(Camera::On), false, false), MemberVideo::On);
    }

    #[test]
    fn an_unknown_call_has_no_members_and_no_tiles() {
        assert_eq!(media_live_member_video(0).to_str(), "{}");
        assert_eq!(media_live_tile_budget(0), 0);
    }
}

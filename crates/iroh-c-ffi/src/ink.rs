//! Marks people draw in a call (docs/ink.md).
//!
//! Each end publishes its own marks, whole, on a latest-value track
//! ([`TRACK`]) in its call broadcast, which only the call's members may
//! read (`CallState::audience`). Each end reads the track from the
//! broadcasts it subscribes to and keeps each peer's marks for the app,
//! which draws them. A mark is a stroke: the tool that drew it, points
//! (0…[`SCALE`] each way), and a color from a fixed palette. The tool says
//! what the points lie on and how the mark behaves; core knows no tool and
//! carries every one, and an app skips a tool it doesn't know. The first,
//! `pen`, draws on the drawer's call screen (its size comes along) and
//! fades. Fading is the app's: a value holds what is on screen now. The
//! value also says whether the end's video is its screen.
//!
//! Marks come from peers, so a value is checked on the way in
//! ([`clean`]): a bounded size before parsing ([`MAX_BYTES`]), and bounded
//! strokes and points after. A value that breaks a bound loses the strokes
//! past it, never the call.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use iroh::EndpointId;
use safer_ffi::prelude::*;
use serde::{Deserialize, Serialize};

/// The latest-value track name in each call broadcast.
pub(crate) const TRACK: &str = "ink";
/// The track's delivery priority: after audio (80) and the viewer reports
/// (70), ahead of video (60). A mark arriving after the video it points at
/// points late.
const PRIORITY: i8 = 65;
/// Points run 0…SCALE across the picture each way.
pub const SCALE: u16 = 4095;
/// Strokes in one value.
pub const MAX_STROKES: usize = 48;
/// Points in one stroke.
pub const MAX_POINTS: usize = 512;
/// Points in one value, all strokes together.
pub const MAX_TOTAL_POINTS: usize = 2048;
/// Bytes of a stroke's tool name.
pub const MAX_TOOL_BYTES: usize = 32;
/// Points each way of a drawer's call screen.
pub const MAX_SIZE: u16 = 8192;
/// Palette entries; a color past them reads as the first.
pub const COLORS: u8 = 8;
/// A value's bytes, refused before parsing. The bounds above keep a real
/// value near 25 KB at most.
const MAX_BYTES: usize = 64 * 1024;
/// How often the publisher looks for a change.
const PERIOD: Duration = Duration::from_millis(66);
/// Bytes a second the track may take: a large value goes out less often
/// while it changes, so drawing never crowds out the call's video.
const BUDGET_BYTES_PER_SEC: u64 = 24 * 1024;
/// After a failed read, the wait before the track opens again; it doubles
/// with each failure in a row, up to [`REOPEN_MAX`].
const REOPEN_AFTER: Duration = Duration::from_millis(500);
const REOPEN_MAX: Duration = Duration::from_secs(8);

/// One stroke on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stroke {
    /// The drawer's number for it, new for each stroke.
    pub id: u32,
    /// The tool that drew it: `pen` (on the call screen, fading), or one a
    /// later app knows.
    pub tool: String,
    /// A palette entry, below [`COLORS`].
    #[serde(default)]
    pub color: u8,
    /// The finger lifted: no more points come.
    #[serde(default)]
    pub done: bool,
    /// x, y, x, y, … each 0…[`SCALE`]; for `pen`, across the drawer's
    /// call screen from its top left.
    pub p: Vec<u16>,
}

/// The track's value: everything one end has drawn that is on screen now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Value {
    #[serde(default)]
    pub strokes: Vec<Stroke>,
    /// The drawer's call screen, width and height in points: a viewer fits
    /// that shape into its own, so writing keeps its shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<[u16; 2]>,
    /// This end's video is its screen. The sharer is in another app, where
    /// no mark reaches them (iOS lets no app draw over another), so a
    /// viewer doesn't draw on it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub screen: bool,
}

/// `value` within every bound: strokes with no tool or one past
/// [`MAX_TOOL_BYTES`], an odd or empty point list, a point past [`SCALE`]
/// or too many points are dropped; strokes past [`MAX_STROKES`] or
/// [`MAX_TOTAL_POINTS`] too (the earliest go first: the newest are the ones
/// being drawn); a color past the palette reads as 0; a screen size of 0
/// or past [`MAX_SIZE`] goes.
pub(crate) fn clean(mut value: Value) -> Value {
    value.strokes.retain(|stroke| {
        let named = (1..=MAX_TOOL_BYTES).contains(&stroke.tool.len());
        let points = stroke.p.len() / 2;
        named && stroke.p.len() % 2 == 0 && (1..=MAX_POINTS).contains(&points) && stroke.p.iter().all(|&v| v <= SCALE)
    });
    if value
        .size
        .is_some_and(|size| size.iter().any(|&side| side == 0 || side > MAX_SIZE))
    {
        value.size = None;
    }
    let mut total = 0;
    let mut keep = 0;
    for stroke in value.strokes.iter().rev() {
        let points = stroke.p.len() / 2;
        if keep == MAX_STROKES || total + points > MAX_TOTAL_POINTS {
            break;
        }
        total += points;
        keep += 1;
    }
    let drop = value.strokes.len() - keep;
    value.strokes.drain(..drop);
    for stroke in &mut value.strokes {
        if stroke.color >= COLORS {
            stroke.color = 0;
        }
    }
    value
}

/// One call's marks: ours to publish, and each peer's as last read.
#[derive(Debug, Default)]
pub(crate) struct Ink {
    /// Our marks and how many times the app set them.
    mine: Mutex<(u64, Value)>,
    /// Told when `mine` changes, for the publisher: nobody draws in most
    /// calls, and it sleeps through them.
    drawn: tokio::sync::watch::Sender<()>,
    /// Each peer's marks, by endpoint id: from the moment its leg opens,
    /// so the app knows who is in the call before anyone draws.
    // carried-state: scope=call, ends=media_live_remove_member drops a member's entry (left);
    // all drop with its MediaCall
    heard: Mutex<BTreeMap<String, Value>>,
    /// The endpoint id our broadcast goes out from (the apps pick each
    /// side's color by the two ids).
    me: Mutex<String>,
    /// Bumped whenever a peer's marks, or `me`, change.
    heard_version: AtomicU64,
}

impl Ink {
    /// The app's marks, whole.
    pub(crate) fn set(&self, value: Value) {
        let value = clean(value);
        let mut mine = lock(&self.mine);
        if mine.1 != value {
            mine.0 += 1;
            mine.1 = value;
            self.drawn.send_replace(());
        }
    }

    /// Our marks if they changed since `published`, with their version.
    fn changed_since(&self, published: Option<u64>) -> Option<(u64, Value)> {
        let mine = lock(&self.mine);
        (published != Some(mine.0) && (mine.0 > 0)).then(|| mine.clone())
    }

    /// Our broadcast goes out from endpoint `id`.
    pub(crate) fn set_me(&self, id: String) {
        let mut me = lock(&self.me);
        if *me != id {
            *me = id;
            self.heard_version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `peer`'s leg opened: it is listed, with no marks, until it draws.
    fn joined(&self, peer: &EndpointId) {
        let mut heard = lock(&self.heard);
        if let std::collections::btree_map::Entry::Vacant(entry) = heard.entry(peer.to_string()) {
            entry.insert(Value::default());
            self.heard_version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `peer`'s marks as just read. Only a listed peer's ([`Self::joined`]):
    /// a reader that read once more as its member left must not list them
    /// again.
    fn heard(&self, peer: &EndpointId, value: Value) {
        let mut heard = lock(&self.heard);
        let Some(marks) = heard.get_mut(&peer.to_string()) else {
            return;
        };
        if *marks != value {
            *marks = value;
            self.heard_version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `peer` left the call: it and its marks are no longer listed.
    pub(crate) fn left(&self, peer: &EndpointId) {
        if lock(&self.heard).remove(&peer.to_string()).is_some() {
            self.heard_version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Every peer's marks with their version and our own id, or `None`
    /// when they are still those of version `since`.
    pub(crate) fn peers_since(&self, since: u64) -> Option<String> {
        let heard = lock(&self.heard);
        let me = lock(&self.me);
        let version = self.heard_version.load(Ordering::Relaxed);
        (version != since).then(|| serde_json::json!({ "version": version, "me": &*me, "peers": &*heard }).to_string())
    }
}

/// Create the marks track on a call broadcast being published: at
/// [`PRIORITY`], each update a group of its own, so a reader that joins
/// late gets the next value whole (as `crate::forward::create_track`).
pub(crate) fn create_track(
    broadcast: &iroh_live::moq_net::broadcast::Producer,
) -> Result<iroh_live::ValueWriter<Value>, iroh_live::ValueError> {
    let opts = iroh_live::ValueOpts::default()
        .with_priority(PRIORITY)
        .with_deltas(false);
    iroh_live::ValueWriter::with_opts(broadcast, TRACK, opts)
}

/// The wait after publishing `bytes` before the next value may go:
/// [`PERIOD`] at least, longer for a large value ([`BUDGET_BYTES_PER_SEC`]).
fn pause_after(bytes: usize) -> Duration {
    Duration::from_millis(bytes as u64 * 1_000 / BUDGET_BYTES_PER_SEC).max(PERIOD)
}

/// Publish call `call`'s marks whenever the app changes them, at most once
/// per [`pause_after`], until the call or the writer goes.
pub(crate) fn spawn_publisher(call: u64, writer: iroh_live::ValueWriter<Value>) -> tokio::task::JoinHandle<()> {
    crate::util::TOKIO_EXECUTOR.spawn(async move {
        let Some(mut drawn) = crate::media::lookup(call).map(|call| call.ink.drawn.subscribe()) else {
            return;
        };
        // What was drawn before this publish goes out too.
        drawn.mark_changed();
        let mut published = None;
        // Ends with the call: its marks go, and `drawn` with them.
        while drawn.changed().await.is_ok() {
            let Some((version, value)) = crate::media::lookup(call).and_then(|call| call.ink.changed_since(published))
            else {
                continue;
            };
            let bytes = serde_json::to_vec(&value).map_or(0, |text| text.len());
            if let Err(error) = writer.update(&value) {
                tracing::info!(target: "quality", call, %error, "marks: not published, stopping");
                return;
            }
            published = Some(version);
            tokio::time::sleep(pause_after(bytes)).await;
        }
    })
}

/// Read `peer`'s marks from its broadcast into call `call` until the
/// subscription ends; the reader stops when the returned guard drops. A
/// failed read or an ended track opens the track again, less and less
/// often (as `crate::forward::spawn_reader`).
pub(crate) fn spawn_reader(call: u64, peer: EndpointId, subscription: &iroh_live::Subscription) -> Reader {
    let subscription = subscription.clone();
    if let Some(call) = crate::media::lookup(call) {
        call.ink.joined(&peer);
    }
    Reader(crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut failures = 0u32;
        loop {
            let error = match open(&subscription) {
                Ok(mut reader) => loop {
                    match reader.latest().await {
                        Ok(Some(value)) => {
                            failures = 0;
                            let Some(call) = crate::media::lookup(call) else {
                                return;
                            };
                            call.ink.heard(&peer, clean(value.value));
                        }
                        Ok(None) => break "the track ended".to_string(),
                        Err(error) => break error.to_string(),
                    }
                },
                Err(error) => error.to_string(),
            };
            failures += 1;
            if failures == 1 {
                tracing::info!(target: "quality", call, %error, "marks: track lost, opening again");
            }
            tokio::select! {
                () = subscription.closed() => return,
                () = tokio::time::sleep(reopen_wait(failures)) => {}
            }
        }
    }))
}

/// Track [`TRACK`] of the broadcast that serves `subscription` now, read at
/// [`PRIORITY`], refusing a value over [`MAX_BYTES`].
fn open(
    subscription: &iroh_live::Subscription,
) -> Result<iroh_live::json::snapshot::Consumer<Value>, iroh_live::moq_net::Error> {
    let track = subscription.broadcast().track(TRACK)?;
    let mut config = iroh_live::json::snapshot::consumer::Config::default();
    config.priority = PRIORITY;
    config.max_size = Some(MAX_BYTES);
    Ok(iroh_live::json::snapshot::Consumer::new(track, config))
}

fn reopen_wait(failures: u32) -> Duration {
    REOPEN_AFTER
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(REOPEN_MAX)
}

/// A running marks reader; dropping it stops the reader.
pub(crate) struct Reader(tokio::task::JoinHandle<()>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Our marks in call `call`, whole: JSON `{"strokes": [{"id", "tool",
/// "color", "done", "p"}], "size": [w, h]}` (docs/ink.md). They go out within a fraction of
/// a second, and every time they change; strokes past a bound are dropped
/// (`MAX_STROKES` and the rest). Returns 0, 1 for an unknown call, 2 for
/// JSON it cannot read.
#[ffi_export]
pub fn media_ink_set(call: u64, value: char_p::Ref<'_>) -> u8 {
    let Some(call) = crate::media::lookup(call) else {
        return 1;
    };
    let text = value.to_str();
    if text.len() > MAX_BYTES {
        return 2;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => {
            call.ink.set(value);
            0
        }
        Err(_) => 2,
    }
}

/// The call's peers' marks: JSON `{"version": n, "me": "<our endpoint id>",
/// "peers": {"<endpoint id>": {"strokes": [...]}}}`, each peer listed from
/// the moment its leg opens; or "" while they are still those of version
/// `since` (pass 0 the first time) or the call is unknown. `me` is empty
/// until the call publishes. Free with `rust_free_string`.
#[ffi_export]
pub fn media_ink_peers(call: u64, since: u64) -> char_p::Box {
    crate::media::lookup(call)
        .and_then(|call| call.ink.peers_since(since))
        .unwrap_or_default()
        .try_into()
        .unwrap_or_else(|_| char_p::new(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(id: u32, tool: &str, points: usize) -> Stroke {
        Stroke {
            id,
            tool: tool.to_owned(),
            color: 1,
            done: true,
            p: (0..points * 2).map(|n| (n % 4096) as u16).collect(),
        }
    }

    #[test]
    fn a_value_keeps_only_strokes_within_bounds() {
        let mut bad_color = stroke(9, "pen", 2);
        bad_color.color = 200;
        let mut past_scale = stroke(4, "pen", 2);
        past_scale.p[1] = SCALE + 1;
        let mut odd = stroke(5, "pen", 2);
        odd.p.pop();
        let value = clean(Value {
            strokes: vec![
                stroke(1, "pen", 3),
                stroke(2, "a-later-tool", 3),
                stroke(3, "", 3),
                past_scale,
                odd,
                stroke(6, "pen", MAX_POINTS + 1),
                stroke(7, &"t".repeat(MAX_TOOL_BYTES + 1), 2),
                stroke(8, "pen", 0),
                bad_color,
            ],
            size: Some([393, 852]),
            ..Value::default()
        });
        let ids: Vec<u32> = value.strokes.iter().map(|s| s.id).collect();
        assert_eq!(ids, [1, 2, 9], "a tool core doesn't know still goes through");
        assert_eq!(value.strokes[2].color, 0, "a color past the palette");
        assert_eq!(value.size, Some([393, 852]));
        for size in [[0, 852], [393, MAX_SIZE + 1]] {
            let value = clean(Value {
                size: Some(size),
                ..Value::default()
            });
            assert_eq!(value.size, None, "{size:?}");
        }
    }

    #[test]
    fn too_many_strokes_or_points_lose_the_earliest() {
        let value = clean(Value {
            strokes: (0..MAX_STROKES as u32 + 5).map(|id| stroke(id, "pen", 2)).collect(),
            ..Value::default()
        });
        assert_eq!(value.strokes.len(), MAX_STROKES);
        assert_eq!(value.strokes[0].id, 5, "the newest are kept");

        // Five strokes of 500 points: 2500 in all, past MAX_TOTAL_POINTS.
        let value = clean(Value {
            strokes: (0..5).map(|id| stroke(id, "pen", 500)).collect(),
            ..Value::default()
        });
        let ids: Vec<u32> = value.strokes.iter().map(|s| s.id).collect();
        assert_eq!(ids, [1, 2, 3, 4]);
    }

    #[test]
    fn marks_go_out_when_set_and_come_in_as_versions() {
        let ink = Ink::default();
        assert!(ink.changed_since(None).is_none(), "nothing drawn yet");
        ink.set(Value {
            strokes: vec![stroke(1, "pen", 2)],
            size: Some([393, 852]),
            screen: false,
        });
        let (version, value) = ink.changed_since(None).expect("drawn");
        assert_eq!(value.strokes.len(), 1);
        assert!(ink.changed_since(Some(version)).is_none(), "published");
        ink.set(value.clone());
        assert!(ink.changed_since(Some(version)).is_none(), "the same marks again");
        ink.set(Value::default());
        assert!(ink.changed_since(Some(version)).is_some(), "cleared is a change");

        let text = serde_json::to_string(&value).expect("encodes");
        assert_eq!(
            text,
            r#"{"strokes":[{"id":1,"tool":"pen","color":1,"done":true,"p":[0,1,2,3]}],"size":[393,852]}"#
        );
        let sharing: Value = serde_json::from_str(r#"{"strokes":[],"screen":true}"#).expect("decodes");
        assert!(sharing.screen);
        assert_eq!(
            serde_json::to_string(&sharing).expect("encodes"),
            r#"{"strokes":[],"screen":true}"#
        );
        let peer = iroh::SecretKey::from_bytes(&[3; 32]).public();
        assert!(ink.peers_since(0).is_none(), "no peer drew");
        ink.joined(&peer);
        assert!(ink.peers_since(0).is_some(), "listed when its leg opens");
        ink.heard(&peer, serde_json::from_str(&text).expect("decodes"));
        let peers = ink.peers_since(1).expect("a peer drew");
        let read: serde_json::Value = serde_json::from_str(&peers).expect("JSON");
        assert_eq!(read["version"], 2);
        assert_eq!(read["peers"][peer.to_string()]["strokes"][0]["p"][3], 3);
        assert!(ink.peers_since(2).is_none(), "nothing new");
        ink.heard(&peer, serde_json::from_str(&text).expect("decodes"));
        assert!(ink.peers_since(2).is_none(), "the same marks again");
    }

    /// A member who leaves is no longer listed, marks and all, and a read
    /// that lands after it left lists no one again; one who comes back is
    /// listed afresh.
    #[test]
    fn a_member_who_left_is_not_listed() {
        let ink = Ink::default();
        let (stays, leaves) = (
            iroh::SecretKey::from_bytes(&[4; 32]).public(),
            iroh::SecretKey::from_bytes(&[5; 32]).public(),
        );
        ink.joined(&stays);
        ink.joined(&leaves);
        ink.heard(
            &leaves,
            Value {
                strokes: vec![stroke(1, "pen", 2)],
                size: None,
                screen: false,
            },
        );
        let version = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect("JSON")["version"].clone();
        let before = ink.peers_since(0).expect("both listed");
        ink.left(&leaves);
        let after = ink.peers_since(0).expect("listed");
        assert_ne!(version(&after), version(&before), "a change the app sees");
        let read: serde_json::Value = serde_json::from_str(&after).expect("JSON");
        let peers = read["peers"].as_object().expect("peers");
        assert_eq!(peers.keys().collect::<Vec<_>>(), [&stays.to_string()]);
        let since = read["version"].as_u64().expect("version");

        ink.heard(&leaves, Value::default());
        assert!(ink.peers_since(since).is_none(), "a late read lists no one again");
        ink.left(&leaves);
        assert!(ink.peers_since(since).is_none(), "leaving twice changes nothing");
        ink.joined(&leaves);
        let read: serde_json::Value = serde_json::from_str(&ink.peers_since(since).expect("back")).expect("JSON");
        assert_eq!(read["peers"][leaves.to_string()]["strokes"], serde_json::json!([]));
    }

    #[test]
    fn a_peer_is_listed_when_its_leg_opens_and_our_id_comes_along() {
        let ink = Ink::default();
        let peer = iroh::SecretKey::from_bytes(&[8; 32]).public();
        ink.joined(&peer);
        let read: serde_json::Value = serde_json::from_str(&ink.peers_since(0).expect("listed")).expect("JSON");
        assert_eq!(read["peers"][peer.to_string()]["strokes"], serde_json::json!([]));
        assert_eq!(read["me"], "", "not published yet");
        ink.joined(&peer);
        assert!(ink.peers_since(1).is_none(), "listed once");
        ink.set_me("me".to_owned());
        let read: serde_json::Value = serde_json::from_str(&ink.peers_since(1).expect("our id")).expect("JSON");
        assert_eq!(read["me"], "me");
    }

    #[test]
    fn a_large_value_waits_longer_before_the_next() {
        assert_eq!(pause_after(100), PERIOD);
        assert_eq!(pause_after(24 * 1024), Duration::from_secs(1));
    }

    /// Any marks a peer can publish (crates/idfon-stress).
    #[test]
    fn any_marks_come_out_within_bounds() {
        let sample = Value {
            strokes: vec![stroke(1, "pen", 3), stroke(2, "a-later-tool", 1)],
            size: Some([390, 844]),
            screen: true,
        };
        let sample = serde_json::to_string(&sample).unwrap();
        idfon_stress::text("marks", &[&sample], |text| {
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                return;
            };
            let value = clean(value);
            assert!(value.strokes.len() <= MAX_STROKES);
            assert!(value.strokes.iter().map(|s| s.p.len() / 2).sum::<usize>() <= MAX_TOTAL_POINTS);
            assert_eq!(clean(value.clone()), value, "clean already");
        });
    }
}

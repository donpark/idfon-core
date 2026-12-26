//! Current decoded-video FFI bridge: each call's incoming video.
//!
//! A 1:1 call (crate::media::MediaCall) watches one peer video
//! (`media_video_start`). A room's group call watches several members at
//! once, one watch per member shown as a tile (`media_video_watch`, idfon-home
//! `docs/group-video-tiles.md` §5.1). Both hand their frames to the call's
//! own renderer (`media_video_set_render_cb`), a member watch with its own
//! `ctx`. A member watch has its own status, error, A/V clock (its member's
//! audio leg) and trouble meter (crate::tiles); it plays the tile level only
//! (§5.2), or the focus level while the app shows that member full screen,
//! and only while the path to that member is direct or a private relay
//! (§5.6). Health reads the process-wide counters below: frames presented
//! and the newest frame the call health follows presented (a 1:1 watch, or
//! the lead member watch).

use iroh_live::media::{Catalog, Player, PlayerConfig, RenditionMode, SubscriptionExt as _, IMMEDIATE_LATENCY};
use iroh_live::{BroadcastTicket, Reach};
use safer_ffi::prelude::*;
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use moq_video::Frame as VideoFrame;

use crate::media::{lookup, MediaCall, STALE_HANDLE};
use idfon_adapt::slide_down::SlideDown;
use idfon_adapt::tile_budget::WatchTrouble;
use idfon_adapt::video_rate::RateMemory;
use idfon_adapt::video_rung::{Rung, SlideUp, Step};
use idfon_adapt::LinkSample;
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// One call's incoming video: the running watch, the shell's renderer, the
/// last error, and what the call's status line shows.
pub(crate) struct CallVideo {
    /// The running watch's stop flag.
    watch: Mutex<Option<Arc<AtomicBool>>>,
    /// The shell's in-memory renderer. `media_video_start` fails without one.
    render: Mutex<Option<(usize, RenderFn)>>,
    error: Mutex<String>,
    info: Mutex<VideoInfo>,
    /// Where to start (`media_video_set_start`).
    start: Mutex<Start>,
    /// The rung the watch settled on (`media_video_settled_start`).
    settled_rung: Mutex<Option<String>>,
    /// The rate our video went out at (`media_video_settled_start`).
    sent: Mutex<RateMemory>,
    /// A group call's member watches, by member (`media_video_watch`).
    // carried-state: scope=call, ends=unwatch removes one; unwatch_all (drain_legs, media_call_close) takes all
    members: Mutex<BTreeMap<EndpointId, Arc<MemberWatch>>>,
    /// Frames the call's watches presented since it opened: health reads
    /// the change over a record or a check ([`frames_presented`]).
    frames: AtomicU64,
}

/// Member watches a call runs at most: the tiles shown, and as many kept
/// a few seconds for a quick return (docs/group-video-tiles.md §3.1).
pub(crate) const MAX_WATCHES: usize = 2 * idfon_adapt::tile_budget::MAX_TILES;

/// One group member's video, shown as a tile.
pub(crate) struct MemberWatch {
    pub(crate) peer: EndpointId,
    stop: Arc<AtomicBool>,
    info: Mutex<VideoInfo>,
    error: Mutex<String>,
    /// The app shows this member full screen: the focus level may play.
    focus: AtomicBool,
    /// Health follows this watch (the ring holder's, or the newest).
    lead: AtomicBool,
    /// Held back now: the path to the member is our free relay (§5.6).
    pub(crate) relayed: AtomicBool,
    /// Whether its frames run late or skip (crate::tiles).
    pub(crate) trouble: Mutex<WatchTrouble>,
    /// When the app started it.
    since: Instant,
}

impl MemberWatch {
    fn set_error(&self, message: impl Into<String>) {
        *lock(&self.error) = message.into();
    }

    /// How long since the last frame reached the tile, if one ever did.
    pub(crate) fn frame_age(&self, now: Instant) -> Option<Duration> {
        lock(&self.info)
            .last_frame_at
            .map(|at| now.saturating_duration_since(at))
    }

    /// Frames reached the tile within the last two seconds.
    pub(crate) fn showing(&self) -> bool {
        lock(&self.info)
            .last_frame_at
            .is_some_and(|at| at.elapsed() < FRAME_IDLE)
    }
}

/// Where a call's video settled, and where the next call with the same
/// contact on the same network starts: the rung their video played on and
/// the rate ours went out at. The shell keeps it as it comes, for up to 30
/// days (`media_video_settled_start`, `media_video_set_start`).
///
/// It carries the [`START_VERSION`] of the logic that wrote it; a start
/// without one, or with another, is ignored, so what an older build settled
/// on never steers this one's video.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Start {
    /// The logic version that wrote it ([`START_VERSION`]); 0 = none.
    #[serde(default)]
    v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rung: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bps: Option<u64>,
}

/// The logic version of a [`Start`]. Bump it whenever what a start means
/// changes: the rung names or ladder, how a rung or rate counts as
/// settled, or how the rate controller or rung policy uses it
/// (`idfon_adapt::video_rate::start_from`, `crate::video_rate`). A start
/// the app kept from older logic is then ignored, and the next call starts
/// fresh and settles anew.
const START_VERSION: u32 = 1;

impl CallVideo {
    pub(crate) const fn new() -> Self {
        Self {
            watch: Mutex::new(None),
            render: Mutex::new(None),
            error: Mutex::new(String::new()),
            info: Mutex::new(VideoInfo::new()),
            start: Mutex::new(Start {
                v: 0,
                rung: None,
                bps: None,
            }),
            settled_rung: Mutex::new(None),
            sent: Mutex::new(RateMemory::new()),
            members: Mutex::new(BTreeMap::new()),
            frames: AtomicU64::new(0),
        }
    }

    /// The call's member watches.
    pub(crate) fn member_watches(&self) -> Vec<Arc<MemberWatch>> {
        lock(&self.members).values().cloned().collect()
    }

    /// `peer`'s member watch, if one runs.
    pub(crate) fn member_watch(&self, peer: &EndpointId) -> Option<Arc<MemberWatch>> {
        lock(&self.members).get(peer).cloned()
    }

    /// The rate the last call settled at, to start ours from (crate::video_rate).
    pub(crate) fn start_bps(&self) -> Option<u64> {
        lock(&self.start).bps
    }

    /// Our video goes out at `bps` at `now` (crate::video_rate).
    pub(crate) fn record_sent(&self, now: Instant, bps: u64) {
        lock(&self.sent).record(now, bps);
    }

    /// Where this call's video settled; `None` when nothing did.
    fn settled_start(&self, now: Instant) -> Option<Start> {
        let rung = lock(&self.settled_rung).clone();
        let bps = lock(&self.sent).settled(now);
        (rung.is_some() || bps.is_some()).then_some(Start {
            v: START_VERSION,
            rung,
            bps,
        })
    }

    fn set_error(&self, message: impl Into<String>) {
        *lock(&self.error) = message.into();
    }
}

/// What the call's status line shows about incoming video: the decoder in use, the last frame's size, and the
/// presented frame rate over the last second.
struct VideoInfo {
    rendition: Option<String>,
    bitrate: Option<u64>,
    /// The rendition's catalog codec string (`avc1.…`, `hev1.…`).
    codec: Option<String>,
    decoder: Option<String>,
    size: Option<(u32, u32)>,
    last_frame_at: Option<Instant>,
    window_start: Option<Instant>,
    window_frames: u32,
    fps: Option<f32>,
}

impl VideoInfo {
    const fn new() -> Self {
        Self {
            rendition: None,
            bitrate: None,
            codec: None,
            decoder: None,
            size: None,
            last_frame_at: None,
            window_start: None,
            window_frames: 0,
            fps: None,
        }
    }

    fn frame(&mut self, size: (u32, u32)) {
        self.size = Some(size);
        let now = Instant::now();
        self.last_frame_at = Some(now);
        let start = *self.window_start.get_or_insert(now);
        self.window_frames += 1;
        let elapsed = now.duration_since(start).as_secs_f32();
        if elapsed >= 1.0 {
            self.fps = Some(self.window_frames as f32 / elapsed);
            self.window_start = Some(now);
            self.window_frames = 0;
        }
    }
}

/// Incoming video for the status line, while frames are arriving.
pub(crate) struct IncomingVideo {
    pub rendition: Option<String>,
    /// [`codec_name`] of the decoded codec; `None` for one it does not name.
    pub codec: Option<&'static str>,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f32>,
    pub hardware: Option<bool>,
    pub bitrate: Option<u64>,
}

/// A video codec's display name from its catalog string (`avc1.`/`avc3.`
/// H.264, `hev1.`/`hvc1.` HEVC); `None` for codecs it does not name.
pub(crate) fn codec_name(codec: &str) -> Option<&'static str> {
    match codec.get(..4) {
        Some("hev1" | "hvc1") => Some("HEVC"),
        Some("avc1" | "avc3") => Some("H.264"),
        _ => None,
    }
}

/// The codec of the call's incoming video, once a frame has arrived.
pub(crate) fn incoming_codec(video: &CallVideo) -> Option<String> {
    lock(&video.info).codec.clone()
}

/// The call's incoming video for its status line, while frames are arriving.
pub(crate) fn incoming_video(video: &CallVideo) -> Option<IncomingVideo> {
    let info = lock(&video.info);
    if info
        .last_frame_at
        .is_none_or(|at| at.elapsed() > Duration::from_secs(2))
    {
        return None;
    }
    let (width, height) = info.size?;
    Some(IncomingVideo {
        rendition: info.rendition.clone(),
        codec: info.codec.as_deref().and_then(codec_name),
        width,
        height,
        fps: info.fps,
        hardware: info.decoder.as_deref().map(|name| name != "openh264"),
        bitrate: info.bitrate,
    })
}

/// Frames `video`'s watches presented since its call opened.
pub(crate) fn frames_presented(video: &CallVideo) -> u64 {
    video.frames.load(Ordering::Relaxed)
}

/// What health reads of `video`'s incoming video: the rendition playing and
/// how long since its last frame (ms), from the watch health follows (the
/// call's 1:1 watch while it runs, else its lead member watch). Each call's
/// own: the last frame any call presented once stood for every call.
pub(crate) fn health_view(video: &CallVideo) -> (Option<String>, Option<u64>) {
    let read = |info: &Mutex<VideoInfo>| {
        let info = lock(info);
        let age = info.last_frame_at.map(|at| at.elapsed().as_millis() as u64);
        (info.rendition.clone(), age)
    };
    if lock(&video.watch).is_some() {
        return read(&video.info);
    }
    lock(&video.members)
        .values()
        .find(|watch| watch.lead.load(Ordering::Relaxed))
        .map_or((None, None), |watch| read(&watch.info))
}

fn present(video: &CallVideo, render: &CallbackRender, target: &Target<'_>, frame: &Arc<VideoFrame>, turns: u32) {
    render.present(frame, turns);
    record_presented_frame(video, target, (frame.surface.width(), frame.surface.height()));
}

/// The clockwise quarter turns the publisher asks players to give its video
/// (the catalog's `video.rotation`): a phone held sideways goes on sending
/// frames shaped like the phone and says how far to turn them
/// (`media_video_set_rotation` on its side).
fn quarter_turns(catalog: &Option<Arc<Catalog>>) -> u32 {
    catalog
        .as_ref()
        .and_then(|catalog| catalog.video.rotation)
        .filter(|rotation| rotation.is_finite())
        .map_or(0, |rotation| ((rotation / 90.0).round() as i64).rem_euclid(4) as u32)
}

/// `pixels` (`width` x `height` packed RGBA) turned `turns` quarter turns
/// clockwise, with its new width and height.
fn turn_rgba(pixels: &[u8], width: u32, height: u32, turns: u32) -> (Vec<u8>, u32, u32) {
    // Square tiles keep the column-wise side of an odd turn in cache.
    const TILE: usize = 32;
    let (w, h) = (width as usize, height as usize);
    let src = &pixels.as_chunks::<4>().0[..w * h];
    let mut out = vec![[0u8; 4]; w * h];
    let turns = turns % 4;
    match turns {
        0 => out.copy_from_slice(src),
        2 => {
            for (i, px) in src.iter().enumerate() {
                out[w * h - 1 - i] = *px;
            }
        }
        _ => {
            for top in (0..h).step_by(TILE) {
                for left in (0..w).step_by(TILE) {
                    for y in top..(top + TILE).min(h) {
                        for x in left..(left + TILE).min(w) {
                            // The turned picture is h wide: a clockwise turn
                            // puts (x, y) at (h-1-y, x), a counterclockwise
                            // one at (y, w-1-x).
                            let at = if turns == 1 {
                                x * h + (h - 1 - y)
                            } else {
                                (w - 1 - x) * h + y
                            };
                            out[at] = src[y * w + x];
                        }
                    }
                }
            }
        }
    }
    let (width, height) = if turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    (out.into_flattened(), width, height)
}

fn record_presented_frame(video: &CallVideo, target: &Target<'_>, size: (u32, u32)) {
    lock(target.info()).frame(size);
    video.frames.fetch_add(1, Ordering::Relaxed);
}

/// Stored as `usize` so the function pointer survives a static `Mutex`.
type RenderFn = unsafe extern "C" fn(*const c_void, *const u8, usize, u32, u32, u64);

/// Register the call's in-memory video renderer before `media_video_start`.
/// Returns 0, or 1 for an unknown call.
///
/// The callback runs on a Rust media thread and is handed a borrowed RGBA
/// buffer valid only for the duration of the call; copy before returning.
/// `len == 0` signals "no live frame" (peer camera off / track ended).
#[ffi_export]
pub fn media_video_set_render_cb(
    call: u64,
    ctx: *const c_void,
    cb: unsafe extern "C" fn(*const c_void, *const u8, usize, u32, u32, u64),
) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    *lock(&call.video.render) = Some((ctx as usize, cb));
    0
}

/// Forget the call's renderer (a running watch keeps the one it started with).
/// No-op for an unknown call.
#[ffi_export]
pub fn media_video_clear_render_cb(call: u64) {
    if let Some(call) = lookup(call) {
        *lock(&call.video.render) = None;
    }
}

/// How long the shell keeps showing a frame without a new decoded one. The
/// publisher keeps its video track open while the camera is off (the encoder
/// idles), so silence is "peer camera off": clear the renderer so the shell
/// drops the stale picture instead of presenting it as live.
const FRAME_IDLE: Duration = Duration::from_secs(2);
/// How often the loop re-checks the stop flag while waiting on the peer.
const STOP_POLL: Duration = Duration::from_millis(100);
/// Early frames held for the audio clock, at most. The wait is capped at
/// 250 ms (av.rs), about 8 frames at 30 fps; each held frame keeps a decoder
/// buffer.
const EARLY_MAX: usize = 16;
/// The longest side of a picture shown from a peer. Everything our apps send
/// is 720x1280 either way round, the shared screen included; this leaves room
/// for 1080p upright or sideways (1088 lines as encoders pad it). A picture
/// costs memory by its area, held up to [`EARLY_MAX`] at once and copied out
/// as RGBA (15 MB at 1920x1920): one 8K rendition from a call member could
/// take the app down, and everyone's sound with it.
const MAX_SIDE: u32 = 1_920;

/// Whether a picture this large is shown ([`MAX_SIDE`]).
fn fits(width: u32, height: u32) -> bool {
    width <= MAX_SIDE && height <= MAX_SIDE
}

/// Watch the peer video in `ticket` for the call, handing decoded frames to
/// the renderer registered with `media_video_set_render_cb(call, ..)`. Replaces
/// the call's running watch. Returns a non-empty string when the watch starts;
/// an empty string means it did not (unknown call, no renderer registered, or
/// a ticket that does not parse), and `media_video_last_error(call)` says why.
/// Later failures also land there.
#[ffi_export]
pub fn media_video_start(call: u64, ticket: char_p::Ref<'_>) -> char_p::Box {
    let not_started = || -> char_p::Box { String::new().try_into().unwrap() };
    let Some(call) = lookup(call) else {
        return not_started();
    };
    stop(&call);
    call.video.set_error(""); // a stale error from the previous watch must not fail this one
                              // A room's members are watched as tiles (`media_video_watch`), each held
                              // to the free-relay rule; a whole-call watch would bypass it.
    if call.is_room() {
        call.video
            .set_error("a room's call watches members with media_video_watch");
        return not_started();
    }
    let Some((ctx, cb)) = *lock(&call.video.render) else {
        call.video
            .set_error("no video renderer: call media_video_set_render_cb first");
        return not_started();
    };
    let ticket = match ticket.to_str().parse::<BroadcastTicket>() {
        Ok(ticket) => ticket,
        Err(error) => {
            call.video.set_error(format!("ticket parse failed: {error}"));
            return not_started();
        }
    };
    let render = CallbackRender { ctx, cb };
    lock(&call.video.info).last_frame_at = None;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut watch = lock(&call.video.watch);
        if call.closed() {
            return not_started();
        }
        *watch = Some(stop.clone());
    }
    // A dedicated thread drives the loop on the shared executor's runtime, so
    // the plane's node and this subscription share one reactor.
    let runtime = crate::util::TOKIO_EXECUTOR.handle().clone();
    std::thread::spawn(move || {
        runtime.block_on(video_loop(call, ticket, render, stop, None));
    });
    "ok".to_owned().try_into().unwrap()
}

/// Where the call's video starts: what `media_video_settled_start` returned
/// at the end of the last call with this contact on this network. Set it
/// before `media_video_start` and `media_live_start`. Empty clears it.
/// Returns 0, 1 for an unknown call, or 2 for a value it cannot read or
/// that older logic wrote (no [`START_VERSION`], or another), which clears
/// it: the call starts fresh, and its own settled start replaces the old
/// one in the app.
#[ffi_export]
pub fn media_video_set_start(call: u64, start: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let (start, status) = read_start(start.to_str());
    if status == 2 {
        tracing::info!(target: "quality", call = call.id, "video start unreadable or from older logic: ignored, starting fresh");
    }
    *lock(&call.video.start) = start;
    status
}

/// The start `text` holds, and `media_video_set_start`'s status for it.
fn read_start(text: &str) -> (Start, u8) {
    if text.is_empty() {
        return (Start::default(), 0);
    }
    match serde_json::from_str::<Start>(text) {
        Ok(start) if start.v == START_VERSION => (start, 0),
        _ => (Start::default(), 2),
    }
}

/// Where the call's video settled: the last rung their video played 10 s on
/// without dropping, and the rate ours went out at over its last minute (less
/// its last seconds). Opaque to the shell: read it before `media_call_close`
/// and keep it per contact and network for `media_video_set_start`. Empty
/// when nothing settled (a short call, no video) or for an unknown call.
#[ffi_export]
pub fn media_video_settled_start(call: u64) -> char_p::Box {
    let start = lookup(call).and_then(|call| call.video.settled_start(Instant::now()));
    let text = start.and_then(|start| serde_json::to_string(&start).ok());
    crate::util::c_text(text.unwrap_or_default())
}

/// Why the call's video watch failed; empty when it did not. For a stale
/// handle, says so.
#[ffi_export]
pub fn media_video_last_error(call: u64) -> char_p::Box {
    let error = match lookup(call) {
        Some(call) => lock(&call.video.error).clone(),
        None => STALE_HANDLE.to_string(),
    };
    crate::util::c_text(error)
}

/// Stop the call's video watch. No-op for an unknown call.
#[ffi_export]
pub fn media_video_stop(call: u64) {
    if let Some(call) = lookup(call) {
        stop(&call);
    }
}

/// Stop `call`'s 1:1 video watch: its loop sees the flag within
/// [`STOP_POLL`], clears the picture, and lets the plane go.
pub(crate) fn stop(call: &MediaCall) {
    {
        let mut info = lock(&call.video.info);
        info.last_frame_at = None;
        info.rendition = None;
    }
    if let Some(watch) = lock(&call.video.watch).take() {
        watch.store(true, Ordering::Relaxed);
    }
}

/// Stop every watch of `call`: the 1:1 one and each member's.
pub(crate) fn stop_all(call: &MediaCall) {
    stop(call);
    unwatch_all(call);
}

/// A member named by its broadcast ticket (as the room roster carries it)
/// or its endpoint id (hex).
fn member_peer(text: &str) -> Option<EndpointId> {
    text.parse::<BroadcastTicket>()
        .map(|ticket| ticket.peer())
        .ok()
        .or_else(|| text.parse::<EndpointId>().ok())
}

/// Watch one member of a room's group call as a tile: its decoded frames go
/// to the call's renderer (`media_video_set_render_cb`) with `ctx` in place
/// of the renderer's own, so the app can tell the tiles apart. `ctx` is an
/// id the app maps to a tile, not a pointer, and a fresh one per watch:
/// frames (and the clearing call, `len == 0`) can land up to half a second
/// after the app let the watch go, and must not reach a newer watch. A watch
/// whose track or session ends starts again on its own (1, 2, 4 … 30 s). Replaces a watch of
/// the same member. The watch plays the tile level only
/// (`media_video_watch_focus` lifts it to the focus level), presents against
/// that member's own audio, and waits without video while the path to the
/// member is our free relay (`media_live_member_video` says `relayed`).
/// Returns a non-empty string when it starts; empty when it does not
/// (unknown call, no renderer, a bad ticket, or already [`MAX_WATCHES`]
/// other members watched), and `media_video_last_error(call)` says why.
/// Stop it with `media_video_unwatch`; closing the call stops them all.
#[ffi_export]
pub fn media_video_watch(call: u64, ticket: char_p::Ref<'_>, ctx: u64) -> char_p::Box {
    let not_started = || -> char_p::Box { String::new().try_into().unwrap() };
    let Some(call) = lookup(call) else {
        return not_started();
    };
    if !call.is_room() {
        call.video.set_error("not a room's call: media_call_set_room first");
        return not_started();
    }
    let Some((_, cb)) = *lock(&call.video.render) else {
        call.video
            .set_error("no video renderer: call media_video_set_render_cb first");
        return not_started();
    };
    let ticket = match ticket.to_str().parse::<BroadcastTicket>() {
        Ok(ticket) => ticket,
        Err(error) => {
            call.video.set_error(format!("ticket parse failed: {error}"));
            return not_started();
        }
    };
    let peer = ticket.peer();
    let watch = Arc::new(MemberWatch {
        peer,
        stop: Arc::new(AtomicBool::new(false)),
        info: Mutex::new(VideoInfo::new()),
        error: Mutex::new(String::new()),
        focus: AtomicBool::new(false),
        lead: AtomicBool::new(true),
        relayed: AtomicBool::new(false),
        trouble: Mutex::new(WatchTrouble::new(Instant::now())),
        since: Instant::now(),
    });
    {
        let mut members = lock(&call.video.members);
        if call.closed() {
            return not_started();
        }
        if !members.contains_key(&peer) && members.len() >= MAX_WATCHES {
            call.video
                .set_error(format!("too many member watches: {MAX_WATCHES} at most"));
            return not_started();
        }
        // The newest watch leads health until the app names another.
        for other in members.values() {
            other.lead.store(false, Ordering::Relaxed);
        }
        if let Some(replaced) = members.insert(peer, watch.clone()) {
            replaced.stop.store(true, Ordering::Relaxed);
        }
    }
    tracing::info!(target: "idfon.media", call = call.id, peer = %peer.fmt_short(), "member watch start");
    let render = CallbackRender { ctx: ctx as usize, cb };
    let stop = watch.stop.clone();
    let runtime = crate::util::TOKIO_EXECUTOR.handle().clone();
    std::thread::spawn(move || {
        runtime.block_on(video_loop(call, ticket, render, stop, Some(watch)));
    });
    "ok".to_owned().try_into().unwrap()
}

/// Stop the watch of one member (its broadcast ticket or endpoint id).
/// Returns 0, or 1 for an unknown call or a member not watched.
#[ffi_export]
pub fn media_video_unwatch(call: u64, peer: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Some(peer) = member_peer(peer.to_str()) else {
        return 1;
    };
    u8::from(!unwatch(&call, &peer))
}

/// Stop the watch of `peer`, if any: the app let it go, or the member left
/// the call (`media_live_remove_member`). A lead watch hands health to the
/// newest watch left. Whether there was one.
pub(crate) fn unwatch(call: &MediaCall, peer: &EndpointId) -> bool {
    let mut members = lock(&call.video.members);
    let Some(watch) = members.remove(peer) else {
        return false;
    };
    watch.stop.store(true, Ordering::Relaxed);
    if watch.lead.load(Ordering::Relaxed) {
        if let Some(next) = members.values().max_by_key(|watch| watch.since) {
            next.lead.store(true, Ordering::Relaxed);
        }
    }
    tracing::info!(target: "idfon.media", call = call.id, peer = %peer.fmt_short(), "member watch stop");
    true
}

/// Stop every member watch: the call's legs were all dropped
/// (`media_live_unsubscribe`, a 1:1 subscribe). The 1:1 watch is not one.
pub(crate) fn unwatch_all(call: &MediaCall) {
    for watch in std::mem::take(&mut *lock(&call.video.members)).into_values() {
        watch.stop.store(true, Ordering::Relaxed);
    }
}

/// The app shows one watched member full screen (1) or as a tile again (0):
/// full screen lets the watch play the focus level, a tile the tile level
/// only (docs/group-video-tiles.md §5.2). Returns 0, or 1 for an unknown
/// call or a member not watched.
#[ffi_export]
pub fn media_video_watch_focus(call: u64, peer: char_p::Ref<'_>, focus: u8) -> u8 {
    let Some(watch) =
        lookup(call).and_then(|call| member_peer(peer.to_str()).and_then(|p| call.video.member_watch(&p)))
    else {
        return 1;
    };
    watch.focus.store(focus != 0, Ordering::Relaxed);
    0
}

/// What one member watch plays now, for a tile's status and for tests:
/// JSON `{"rendition", "codec", "width", "height", "fps", "hardware",
/// "relayed"}` while frames arrive (`hardware`: decoded by the platform's
/// codec, not OpenH264), `{"relayed": bool}` otherwise, with `"error"` when
/// the last run failed (it retries on its own). Empty for an unknown call or
/// a member not watched.
#[ffi_export]
pub fn media_video_watch_info(call: u64, peer: char_p::Ref<'_>) -> char_p::Box {
    let Some(watch) =
        lookup(call).and_then(|call| member_peer(peer.to_str()).and_then(|p| call.video.member_watch(&p)))
    else {
        return crate::util::c_text(String::new());
    };
    let relayed = watch.relayed.load(Ordering::Relaxed);
    let info = lock(&watch.info);
    let live = info.last_frame_at.is_some_and(|at| at.elapsed() < FRAME_IDLE);
    let value = match (live, info.size) {
        (true, Some((width, height))) => serde_json::json!({
            "rendition": info.rendition,
            "codec": info.codec.as_deref().and_then(codec_name),
            "width": width,
            "height": height,
            "fps": info.fps.map(|fps| (fps * 10.0).round() / 10.0),
            "hardware": info.decoder.as_deref().map(|name| name != "openh264"),
            "relayed": relayed,
        }),
        _ => {
            let error = lock(&watch.error).clone();
            if error.is_empty() {
                serde_json::json!({ "relayed": relayed })
            } else {
                serde_json::json!({ "relayed": relayed, "error": error })
            }
        }
    };
    crate::util::c_text(value.to_string())
}

/// Health (the call record, `pnpm call-logs`) follows this member's watch:
/// the app names the ring holder's tile. Without it, the newest watch.
/// Returns 0, or 1 for an unknown call or a member not watched.
#[ffi_export]
pub fn media_video_watch_lead(call: u64, peer: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Some(peer) = member_peer(peer.to_str()) else {
        return 1;
    };
    let members = lock(&call.video.members);
    if !members.contains_key(&peer) {
        return 1;
    }
    for (id, watch) in members.iter() {
        watch.lead.store(*id == peer, Ordering::Relaxed);
    }
    0
}

/// The shell's in-memory renderer: decoded RGBA frames go straight to its
/// callback. Frames arrive shared (`Arc`) from the player, so it borrows them.
struct CallbackRender {
    ctx: usize,
    cb: RenderFn,
}

impl CallbackRender {
    /// Hands the shell `frame` turned `turns` quarter turns clockwise, so
    /// every surface (call screen, floating tile, Picture in Picture) shows
    /// it upright without knowing about turns.
    fn present(&self, frame: &Arc<VideoFrame>, turns: u32) {
        #[cfg(target_os = "android")]
        if buffers::present(self.ctx, frame, turns) {
            return;
        }
        let Ok(rgba) = frame.surface.to_rgba(&moq_video::convert::Config::default()) else {
            return;
        };
        let turned;
        let (data, width, height) = if turns.is_multiple_of(4) {
            (rgba.data(), rgba.width(), rgba.height())
        } else {
            turned = turn_rgba(rgba.data(), rgba.width(), rgba.height(), turns);
            (turned.0.as_slice(), turned.1, turned.2)
        };
        let pts_ms = frame.timestamp.as_millis().unwrap_or(0) as u64;
        unsafe {
            (self.cb)(
                self.ctx as *const c_void,
                data.as_ptr(),
                data.len(),
                width,
                height,
                pts_ms,
            );
        }
    }

    /// No live frames are available any more (peer camera off / track ended).
    fn clear(&self) {
        unsafe { (self.cb)(self.ctx as *const c_void, std::ptr::null(), 0, 0, 0, 0) };
    }
}

/// Android: a decoded picture stays in graphics memory, an `AHardwareBuffer`,
/// and reading it back as RGBA cost a third of a video call's CPU on a 2020
/// tablet. A shell that draws with the GPU takes the buffer itself.
#[cfg(target_os = "android")]
pub mod buffers {
    use std::{
        ffi::c_void,
        sync::{Arc, OnceLock},
    };

    use moq_video::{
        color::{Matrix, Range},
        Color, Frame, Surface,
    };
    use safer_ffi::prelude::*;

    /// A picture in the decoder's own buffer, and how to draw it.
    #[derive_ReprC]
    #[repr(C)]
    pub struct VideoBuffer {
        /// The `AHardwareBuffer *`, 4:2:0.
        buffer: *mut c_void,
        /// The picture within the buffer, in pixels.
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        /// Clockwise quarter turns that stand it upright, 0 to 3.
        turns: u32,
        /// 0 for BT.601, 1 for BT.709, 2 for BT.2020.
        matrix: u32,
        /// 1 when the samples use all 256 values, 0 for video's 16 to 235.
        full_range: u32,
    }

    type BufferFn = unsafe extern "C" fn(*const c_void, *const VideoBuffer, *mut c_void) -> u8;

    // carried-state: scope=process, ends=never: the shell's one function, set at its start-up
    static DRAW: OnceLock<BufferFn> = OnceLock::new();

    /// Hand every watch's pictures to `cb` as the decoder's buffers, instead of
    /// RGBA to the call's renderer. Set once, before the first watch; a second
    /// call does nothing. "No live frame" still goes to the renderer.
    ///
    /// `cb` gets the renderer's `ctx`, the picture (valid during the call) and
    /// a hold on it. It returns 1 to keep the hold, to be given back with
    /// `media_video_buffer_release` once the GPU has read the picture, or 0 to
    /// decline: that picture goes to the renderer as RGBA. The decoder has a
    /// few buffers and waits for the ones held.
    #[ffi_export]
    pub fn media_video_set_buffer_cb(cb: unsafe extern "C" fn(*const c_void, *const VideoBuffer, *mut c_void) -> u8) {
        let _ = DRAW.set(cb);
    }

    /// Give back a picture the buffer callback kept. Any thread; once each.
    ///
    /// # Safety
    ///
    /// `hold` came from the callback, which returned 1 for it, and is not used
    /// again.
    #[ffi_export]
    pub unsafe fn media_video_buffer_release(hold: *mut c_void) {
        if !hold.is_null() {
            drop(unsafe { Box::from_raw(hold.cast::<Arc<Frame>>()) });
        }
    }

    /// Whether the shell took `frame`'s buffer.
    pub(super) fn present(ctx: usize, frame: &Arc<Frame>, turns: u32) -> bool {
        let (Some(draw), Surface::HardwareBuffer(picture)) = (DRAW.get(), &frame.surface) else {
            return false;
        };
        let color = frame.surface.color().unwrap_or_else(|| Color::infer(frame.size()));
        let buffer = VideoBuffer {
            buffer: picture.buffer().as_ptr(),
            left: picture.left(),
            top: picture.top(),
            width: picture.width(),
            height: picture.height(),
            turns: turns % 4,
            matrix: match color.matrix {
                Matrix::Bt709 => 1,
                Matrix::Bt2020 => 2,
                _ => 0,
            },
            full_range: u32::from(color.range == Range::Full),
        };
        let hold = Box::into_raw(Box::new(frame.clone())).cast::<c_void>();
        let taken = unsafe { draw(ctx as *const c_void, &buffer, hold) } != 0;
        if !taken {
            unsafe { media_video_buffer_release(hold) };
        }
        taken
    }
}

/// What a watch shows into: the call's 1:1 video, or one member's tile.
enum Target<'a> {
    OneToOne(&'a CallVideo),
    Member(&'a MemberWatch),
}

impl Target<'_> {
    fn info(&self) -> &Mutex<VideoInfo> {
        match self {
            Target::OneToOne(video) => &video.info,
            Target::Member(watch) => &watch.info,
        }
    }

    fn set_error(&self, message: impl Into<String>) {
        match self {
            Target::OneToOne(video) => video.set_error(message),
            Target::Member(watch) => watch.set_error(message),
        }
    }

    /// Health follows this watch: the 1:1 one, or the lead member watch.
    fn health(&self) -> bool {
        match self {
            Target::OneToOne(_) => true,
            Target::Member(watch) => watch.lead.load(Ordering::Relaxed),
        }
    }

    fn member(&self) -> Option<&MemberWatch> {
        match self {
            Target::OneToOne(_) => None,
            Target::Member(watch) => Some(watch),
        }
    }
}

/// Whether two reads of a member's leg are the same link.
fn same_leg(a: &Option<Arc<crate::media::LegLink>>, b: &Option<Arc<crate::media::LegLink>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// How one player run of a watch ended.
enum Ended {
    /// The watch was stopped, or the track or session ended.
    Done,
    /// The path to the member turned to our free relay: the watch waits
    /// for a direct path (decision 1, docs/group-video-tiles.md §5.6).
    Relayed,
    /// The peer says its camera is off and nothing shows: the watch waits
    /// for the camera ([`RESTS`]).
    CameraOff,
}

/// Whether a 1:1 watch holds no player while the peer says its camera is off
/// (crate::camera). A publisher lists its video from the start of the call,
/// camera or not, and a player that gets no first picture opens again every
/// 15 s (moq-ext-player's `SWITCH_DEADLINE`): a decoder here and, for the new
/// subscription, an encoder there, for as long as a voice call lasts. Only
/// Android so far. Check: `a_camera_that_is_off_is_not_watched`.
const RESTS: bool = cfg!(any(test, target_os = "android"));

/// Whether the peer of `call` that publishes `ticket` says its camera is off.
/// One that says nothing may have it on.
fn camera_off(call: &MediaCall, ticket: &BroadcastTicket) -> bool {
    call.leg(&ticket.peer()).and_then(|leg| leg.camera.get()) == Some(crate::camera::Camera::Off)
}

/// Whether a group member's video may ride `conn`'s selected path: a direct
/// path, or a relay that is not one of the shared free ones
/// (`idfon_core::affinity::shared_relays`). On the free tier, video between
/// members who reach each other only through our relay would not fit its
/// 1 Mbit/s per client and would multiply relay egress, so they get the
/// speaking line instead; a paid relay (another URL) carries it. No selected
/// path yet reads as not allowed. Their audio keeps the relay.
///
/// Known gap: this reads the viewer's selected path, and each side picks its
/// own. While the publisher's still rides the relay after the viewer's went
/// direct (or the other way), some video can cross the relay; nothing on the
/// publisher's side enforces the rule yet (Fable 5.2 review, 2026-12-19).
pub(crate) fn group_video_allowed(conn: &iroh::endpoint::Connection) -> bool {
    group_path(conn) == GroupPath::Allowed
}

/// What `conn`'s selected path means for group video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupPath {
    /// Direct, or a relay that is not a shared free one.
    Allowed,
    /// One of the shared free relays: the member reads `relayed`.
    FreeRelay,
    /// No path selected yet.
    None,
}

pub(crate) fn group_path(conn: &iroh::endpoint::Connection) -> GroupPath {
    let paths = conn.paths();
    let Some(selected) = paths.iter().find(|path| path.is_selected()) else {
        return GroupPath::None;
    };
    if idfon_core::affinity::Paths::direct_or_private_relay().allows(&selected) {
        GroupPath::Allowed
    } else {
        GroupPath::FreeRelay
    }
}

/// A member watch with no session to its member this long starts over
/// with a fresh subscribe.
const NO_SESSION_FOR: Duration = Duration::from_secs(10);
/// A member watch that ended (its track or session, or a failed start)
/// starts again after this, doubling up to [`RETRY_MAX`]; a run that showed
/// frames resets it (docs/group-video-tiles.md §7.3).
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// The same for a 1:1 call's video: one watch, and the only picture there is.
const RETRY_MAX_ONE_TO_ONE: Duration = Duration::from_secs(5);

/// How often a member watch reads its path for the relay rule.
const PATH_CHECK: Duration = Duration::from_millis(500);

async fn video_loop(
    call: Arc<MediaCall>,
    ticket: BroadcastTicket,
    render: CallbackRender,
    stop: Arc<AtomicBool>,
    member: Option<Arc<MemberWatch>>,
) {
    // A watch keeps trying while the app holds it: the audio leg treats a
    // lost track or session as passing, and so does the picture. A 1:1 watch
    // used to run once, so after an outage long enough to close the session
    // the sound came back and the video didn't until the next call.
    let retry_max = if member.is_some() {
        RETRY_MAX
    } else {
        RETRY_MAX_ONE_TO_ONE
    };
    let mut wait = RETRY_FIRST;
    loop {
        let target = match &member {
            Some(watch) => Target::Member(watch),
            None => Target::OneToOne(&call.video),
        };
        let shown = lock(target.info()).last_frame_at;
        watch_run(&call, &ticket, &render, &stop, target).await;
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let (now_shown, error) = match &member {
            Some(watch) => (lock(&watch.info).last_frame_at, lock(&watch.error).clone()),
            None => (lock(&call.video.info).last_frame_at, lock(&call.video.error).clone()),
        };
        if now_shown != shown {
            wait = RETRY_FIRST;
        }
        tracing::info!(
            target: "quality",
            call = call.id,
            retry_ms = wait.as_millis() as u64,
            tile = member.is_some(),
            error = %error,
            "video watch ended: retrying"
        );
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(STOP_POLL).await;
        }
        wait = (wait * 2).min(retry_max);
    }
}

/// Watches started, first runs and retries.
// carried-state: scope=process, ends=process exit; test builds only, read as a difference
#[cfg(test)]
static WATCH_RUNS: AtomicU64 = AtomicU64::new(0);

/// One watch, from the subscribe until it ends.
async fn watch_run(
    call: &Arc<MediaCall>,
    ticket: &BroadcastTicket,
    render: &CallbackRender,
    stop: &Arc<AtomicBool>,
    target: Target<'_>,
) {
    #[cfg(test)]
    WATCH_RUNS.fetch_add(1, Ordering::Relaxed);
    let member = target.member();
    // The shared media plane's node: the audio leg's subscription already
    // holds a session to this peer, so the video subscription rides it. The
    // loop holds the plane until it ends.
    let session = match crate::media::plane(&call.identity()).await {
        Ok(session) => session,
        Err(error) => {
            target.set_error(format!("live init failed: {error:#}"));
            if member.is_some() {
                render.clear();
            }
            return;
        }
    };
    // A subscribe to a broadcast that is not there (yet, or any more) waits
    // for it indefinitely: poll the stop flag so a stop still ends the loop
    // and lets the plane go.
    let subscribe = session
        .node
        .subscribe(ticket.path().clone(), Reach::Direct(ticket.peer()));
    let subscription = tokio::select! {
        subscription = subscribe => match subscription {
            Ok(subscription) => subscription,
            Err(error) => {
                target.set_error(format!("video subscribe failed: {error}"));
                if member.is_some() {
                    render.clear();
                }
                return;
            }
        },
        _ = async {
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(STOP_POLL).await;
            }
        } => return,
    };
    let remote = subscription.remote_broadcast();
    // The publisher lists its video once its encoder is probed, and a sender
    // without video never does. The first catalog is therefore audio-only or
    // empty; wait for a rendition (one this side shows, `ladder`) instead of
    // failing on that snapshot. A listed one may still have its camera off.
    let mut catalog = remote.catalog();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if !ladder(&catalog.borrow()).is_empty() {
            break;
        }
        // WARNING: Regression Zone. The broadcast can end while this waits
        // (an outage before the camera was ever on), and its catalog then
        // stays as it is for good: until 2026-12-23 the wait never ended, the
        // audio leg came back on a new session, and a camera switched on after
        // that showed nothing until hang-up. End the run, so `video_loop`
        // subscribes again. Check:
        // `a_watch_waiting_for_the_camera_survives_the_broadcasts_end`.
        if remote.is_closed() {
            target.set_error("the broadcast ended before its video");
            if member.is_some() {
                render.clear();
            }
            return;
        }
        let _ = tokio::time::timeout(STOP_POLL, catalog.changed()).await;
    }
    loop {
        if let Some(watch) = target.member() {
            // Decision 1: no group video over the free relay. Wait, holding
            // no player (so the member sends this viewer nothing), until the
            // path is direct again.
            let mut no_session_since: Option<Instant> = None;
            loop {
                if stop.load(Ordering::Relaxed) {
                    render.clear();
                    return;
                }
                let path = subscription.session().map(|session| group_path(session.connection()));
                let relayed = path == Some(GroupPath::FreeRelay);
                if watch.relayed.swap(relayed, Ordering::Relaxed) != relayed {
                    tracing::info!(target: "quality", call = call.id, relayed, "tile path");
                }
                if path == Some(GroupPath::Allowed) {
                    break;
                }
                // No session at all is not the relay: after a while, start
                // over (a redial may have left this subscription behind).
                if path.is_none() {
                    let since = *no_session_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= NO_SESSION_FOR {
                        watch.set_error("no session to the member");
                        render.clear();
                        return;
                    }
                } else {
                    no_session_since = None;
                }
                tokio::time::sleep(PATH_CHECK).await;
            }
        } else if RESTS {
            while camera_off(call, ticket) {
                // As above: a broadcast that ended says nothing more.
                if stop.load(Ordering::Relaxed) || remote.is_closed() {
                    render.clear();
                    return;
                }
                tokio::time::sleep(STOP_POLL).await;
            }
        }
        match play(
            call,
            ticket,
            render,
            stop,
            &target,
            &subscription,
            &remote,
            &mut catalog,
            &session,
        )
        .await
        {
            Ended::Relayed | Ended::CameraOff => {
                render.clear();
                continue;
            }
            Ended::Done => break,
        }
    }
    // Track ended or the session stopped: nothing is live any more.
    render.clear();
    drop(subscription);
}

/// The rungs a member watch may play: the tile level, and the focus level
/// while the app shows the member full screen (docs/group-video-tiles.md
/// §5.2). Cut before the rung policy sees the ladder, so SlideUp neither
/// starts nor climbs above it. A publisher without the group ladder (no
/// `tile` rung) gives its lowest rung as the tile, and the one above it as
/// the focus level.
fn member_ladder(rungs: Vec<Rung>, focus: bool) -> Vec<Rung> {
    let mut rungs = rungs;
    rungs.sort_by(|a, b| (a.bitrate, &a.name).cmp(&(b.bitrate, &b.name)));
    let tile = rungs
        .iter()
        .position(|rung| rung.name == crate::media::TILE_RUNG)
        .or((!rungs.is_empty()).then_some(0));
    let Some(tile) = tile else {
        return Vec::new();
    };
    let focus_rung = focus
        .then(|| {
            rungs
                .iter()
                .position(|rung| rung.name == crate::media::FOCUS_RUNG)
                .or((tile + 1 < rungs.len()).then_some(tile + 1))
        })
        .flatten();
    let mut cut = vec![rungs[tile].clone()];
    if let Some(focus) = focus_rung.filter(|focus| *focus != tile) {
        cut.push(rungs[focus].clone());
    }
    cut
}

/// The ladder a watch's rung policy gets: the catalog's whole ladder for a
/// 1:1 watch, the cut one for a member watch.
fn watch_ladder(target: &Target<'_>, catalog: &Option<Arc<Catalog>>) -> Vec<Rung> {
    match target.member() {
        None => ladder(catalog),
        Some(watch) => member_ladder(ladder(catalog), watch.focus.load(Ordering::Relaxed)),
    }
}

/// One player run of a watch: pinned to a rung, presenting frames against
/// the audio clock, until it is stopped, the track ends, or (a member watch)
/// the path turns to our free relay.
#[allow(
    clippy::too_many_arguments,
    reason = "one run's borrowed state; a struct would only rename it"
)]
async fn play(
    call: &Arc<MediaCall>,
    ticket: &BroadcastTicket,
    render: &CallbackRender,
    stop: &Arc<AtomicBool>,
    target: &Target<'_>,
    subscription: &iroh_live::Subscription,
    remote: &iroh_live::media::RemoteBroadcast,
    catalog: &mut tokio::sync::watch::Receiver<Option<Arc<Catalog>>>,
    plane: &crate::media::MediaPlane,
) -> Ended {
    // A member's video presents against that member's own audio clock and
    // drops a climb when that member's audio runs dry (`LegLink`); a 1:1
    // watch uses the call's. A member's leg is read again on every tick: a
    // leg added after the watch, or removed and added again, is a new link.
    let mut leg = target.member().and_then(|watch| call.leg(&watch.peer));
    let unanchored = crate::av::Clock::new();
    let no_dry = AtomicU64::new(0);
    let member = target.member().is_some();
    let decide = |leg: &Option<Arc<crate::media::LegLink>>, pts_us: u64| match (member, leg) {
        (false, _) => call.av.decide(pts_us),
        (true, Some(leg)) => leg.clock.decide(pts_us),
        (true, None) => unanchored.decide(pts_us),
    };
    let dry_of = |leg: &Option<Arc<crate::media::LegLink>>| -> u64 {
        match (member, leg) {
            (false, _) => call.audio_dry.load(Ordering::Relaxed),
            (true, Some(leg)) => leg.audio_dry.load(Ordering::Relaxed),
            (true, None) => no_dry.load(Ordering::Relaxed),
        }
    };
    // WARNING: Regression Zone. The player stays pinned (never
    // `RenditionMode::Auto`): upstream's automatic choice trusts the delivery
    // estimate, which read ~5 Mbps on a link carrying ~650 kbps, and it held
    // 720p at 2-9 fps (2026-12-02). A 1:1 call starts on the top rung, whose
    // publisher follows this link with its rate (idfon_adapt::slide_down); a
    // group call starts at the bottom and climbs on proof
    // (idfon_adapt::video_rung). The player holds whichever rung it is pinned
    // to. Audio stays with the audio leg; video presents on arrival here and
    // against the audio playout clock below (av.rs). The last call's settled
    // rung (`media_video_set_start`) steers a group call's start only: a 1:1
    // call opens the top rung whatever the last one settled on. A member
    // watch (a room's tile) gets its ladder cut at the tile level, or the
    // focus level while shown full screen (`member_ladder`), and keeps no
    // settled rung: time held by the cut is not a rung the link chose.
    let link = subscription.serving_link().map(|link| link_sample(&link.sample));
    let hint = match target {
        Target::OneToOne(video) => lock(&video.start).rung.clone(),
        Target::Member(_) => None,
    };
    let one_to_one = target.member().is_none() && !call.is_group_peer(&ticket.peer());
    let mut focus = target.member().map(|watch| watch.focus.load(Ordering::Relaxed));
    let mut abr = Abr::new(
        one_to_one,
        watch_ladder(target, &catalog.borrow_and_update()),
        Instant::now(),
        link.as_ref(),
        hint.as_deref(),
    );
    tracing::info!(
        target: "quality",
        call = call.id,
        rung = abr.target_name(),
        reason = abr.start_reason(),
        tile = target.member().is_some(),
        "video rung start"
    );
    let config = PlayerConfig::default()
        .with_latency(IMMEDIATE_LATENCY)
        .with_rendition(RenditionMode::Pinned(abr.target_name().to_owned()));
    let player = match remote.play(config) {
        Ok(player) => player,
        Err(error) => {
            target.set_error(format!("video player failed: {error}"));
            return Ended::Done;
        }
    };
    let status = player.status();
    // Admission must measure the video leg's actual delivery, not only audio
    // goodput; attach this subscription after the audio leg so it is sampled.
    let attach_health = || {
        if let Some(peer_session) = subscription.session() {
            crate::health::attach_video(
                call,
                &plane.endpoint,
                peer_session.connection(),
                crate::health::signals_of(subscription),
            );
        }
    };
    let mut health_attached = target.health();
    if health_attached {
        attach_health();
    }
    let mut frames = player.video_frames();
    let mut stop_poll = tokio::time::interval(STOP_POLL);
    let mut path_checked = Instant::now();
    // WARNING: Regression Zone. Never await anything in this loop except
    // through the select below. `VideoFrames::next` is a latest-frame slot: a
    // loop that slept on one frame (the A/V wait) lost the frames behind it,
    // and calls rendered 10-15 fps instead of 30 for two weeks (fixed
    // 2026-12-02). Early frames wait in `early` while the loop keeps reading.
    // Check with `scripts/video-pair.sh`: 30 fps on both sides.
    let mut early: VecDeque<(Arc<VideoFrame>, Instant)> = VecDeque::new();
    let mut audio_dry_seen = dry_of(&leg);
    let mut last_frame_at = Instant::now();
    let mut cleared = false;
    // The path the peer's frames ride, for the forward delay's baseline
    // (crate::forward): this watch's own key (a later watch's path counter
    // starts over) with the player's path generation, which counts changes
    // of the serving link and of its selected path. Read each tick.
    let watch_key: u64 = rand::random();
    let path_of = |generation: u64| {
        use std::hash::{Hash as _, Hasher as _};
        let mut key = std::collections::hash_map::DefaultHasher::new();
        (watch_key, generation).hash(&mut key);
        key.finish()
    };
    let mut path_generation = player.stats().network.map_or(0, |network| network.path_generation);
    let mut round_trip = crate::forward::RoundTrip::default();
    let mut oversized = false;
    while !stop.load(Ordering::Relaxed) {
        let next_due = early.front().map(|(_, due)| tokio::time::Instant::from_std(*due));
        let frame = tokio::select! {
            _ = stop_poll.tick() => {
                if stop.load(Ordering::Relaxed) { break; }
                let now = Instant::now();
                if let Some(network) = player.stats().network {
                    call.forward.bound(ticket.peer(), round_trip.most(&link_sample(&network)));
                    if network.path_generation != path_generation {
                        let first = path_generation == 0;
                        path_generation = network.path_generation;
                        if !first {
                            tracing::info!(target: "quality", call = call.id, tile = target.member().is_some(), "incoming video: new path; its forward delay starts over");
                        }
                    }
                }
                // WARNING: Regression Zone. Idle is measured from the last
                // frame, never with a timeout built per pass: this branch runs
                // every 100 ms, so a per-pass timeout restarts before it fires
                // and a silent track never cleared the picture.
                if !cleared && now.duration_since(last_frame_at) >= FRAME_IDLE {
                    early.clear();
                    render.clear();
                    cleared = true;
                }
                if let Some(watch) = target.member() {
                    if now.duration_since(path_checked) >= PATH_CHECK {
                        path_checked = now;
                        let allowed = subscription
                            .session()
                            .is_some_and(|session| group_video_allowed(session.connection()));
                        if !allowed {
                            // The wait loop says whether it is the relay.
                            return Ended::Relayed;
                        }
                    }
                    // The app opened or closed this member full screen: cut
                    // the ladder again and start over on it.
                    let wants_focus = watch.focus.load(Ordering::Relaxed);
                    if focus != Some(wants_focus) {
                        focus = Some(wants_focus);
                        let link = player.stats().network.as_ref().map(link_sample);
                        abr = Abr::new(false, watch_ladder(target, &catalog.borrow()), now, link.as_ref(), None);
                        tracing::info!(target: "quality", call = call.id, focus = wants_focus, rung = abr.target_name(), "tile focus");
                        player.set_rendition(RenditionMode::Pinned(abr.target_name().to_owned()));
                    }
                    if target.health() && !health_attached {
                        attach_health();
                    }
                    health_attached = target.health();
                }
                if catalog.has_changed().unwrap_or(false) {
                    let link = player.stats().network.as_ref().map(link_sample);
                    let next = Abr::new(
                        one_to_one,
                        watch_ladder(target, &catalog.borrow_and_update()),
                        now,
                        link.as_ref(),
                        hint.as_deref(),
                    );
                    if !next.rungs().is_empty() && next.rungs() != abr.rungs() {
                        // A new ladder: start on it again.
                        abr = next;
                        player.set_rendition(RenditionMode::Pinned(abr.target_name().to_owned()));
                    }
                }
                abr.set_playing(status.borrow().rendition.as_deref(), now);
                if let Some(watch) = target.member() {
                    let now_leg = call.leg(&watch.peer);
                    if !same_leg(&leg, &now_leg) {
                        leg = now_leg;
                        audio_dry_seen = dry_of(&leg);
                    }
                }
                // Voice first: audio that ran dry undoes a climb on trial
                // (SlideUp) or, repeated, drops the top rung (SlideDown).
                let audio_dry = dry_of(&leg);
                if audio_dry != audio_dry_seen {
                    audio_dry_seen = audio_dry;
                    if let Some(step) = abr.audio_dry(now) {
                        pin(&player, &abr, step, call.id);
                        continue;
                    }
                }
                let network = player.stats().network.as_ref().map(link_sample);
                let sending = call.forward.sending_from(&ticket.peer(), now);
                if let Some(step) = abr.tick(now, network.as_ref(), sending) {
                    pin(&player, &abr, step, call.id);
                }
                if let Target::OneToOne(video) = target {
                    let full = abr.rungs().iter().filter_map(|rung| rung.bitrate).max();
                    crate::call_quality::note(call, now, |quality| match (cleared, sending, full) {
                        (true, ..) => quality.no_video(),
                        (false, Some(sending), Some(full)) => quality.video(now, sending, full),
                        _ => {}
                    });
                    if let Some(settled) = abr.settled_name() {
                        let mut kept = lock(&video.settled_rung);
                        if kept.as_deref() != Some(settled) {
                            *kept = Some(settled.to_owned());
                        }
                    }
                    if RESTS && cleared && camera_off(call, ticket) {
                        return Ended::CameraOff;
                    }
                }
                continue;
            }
            _ = tokio::time::sleep_until(next_due.unwrap_or_else(tokio::time::Instant::now)), if next_due.is_some() => {
                // Show the newest frame now due; older due ones would flash by unseen.
                let now = Instant::now();
                let mut due = None;
                while early.front().is_some_and(|(_, at)| *at <= now) {
                    due = early.pop_front();
                }
                if let Some((frame, _)) = due {
                    let turns = quarter_turns(&catalog.borrow());
                    present(&call.video, render, target, &frame, turns);
                }
                continue;
            }
            // Cancel-safe, so the other branches can win without losing a frame.
            frame = frames.next() => match frame {
                Some(frame) => frame,
                None => break,
            }
        };
        // The catalog's sizes are the peer's word (`ladder`): what was
        // decoded is what counts. Not shown and not held, so a picture that
        // was up clears as with the camera off.
        let (width, height) = (frame.surface.width(), frame.surface.height());
        if !fits(width, height) {
            if !std::mem::replace(&mut oversized, true) {
                tracing::warn!(target: "quality", call = call.id, width, height, "incoming video: picture too large; not shown");
            }
            continue;
        }
        last_frame_at = Instant::now();
        cleared = false;
        let (rendition, decoder) = {
            let status = status.borrow();
            (status.rendition.clone(), status.decoder.clone())
        };
        abr.set_playing(rendition.as_deref(), last_frame_at);
        {
            let mut info = lock(target.info());
            if info.rendition != rendition {
                let config = rendition.as_ref().and_then(|name| {
                    remote
                        .catalog()
                        .borrow()
                        .as_ref()
                        .and_then(|catalog| catalog.video.renditions.get(name).cloned())
                });
                info.bitrate = config.as_ref().and_then(|config| config.bitrate);
                info.codec = config.map(|config| config.codec.to_string());
                info.rendition = rendition;
            }
            if info.decoder != decoder {
                if let Some(name) = decoder.as_deref() {
                    tracing::info!(target: "quality", call = call.id, decoder = name, tile = target.member().is_some(), "video decoder");
                }
            }
            info.decoder = decoder;
        }
        // The sender's number, and its track may count in seconds: kept to
        // one the lateness sums below can hold.
        let pts_us = frame.timestamp.as_micros().unwrap_or(0).min(1 << 62) as u64;
        if let Some(watch) = target.member() {
            lock(&watch.trouble).frame(last_frame_at, pts_us);
        }
        // Timed when its data landed, not when its decoder gave it back; a
        // frame whose landing isn't known is left out.
        //
        // WARNING: Regression Zone. Timed after the decoder, a decoder that
        // slowed down read as a queue on the path: on a real call (2026-12-26)
        // a tablet reported 30-40 ms from the moment its own camera came on,
        // with a steady round trip of 8-13 ms and nothing lost. The other side
        // cut its picture from 1.4 Mbps to 170 kbps and needed 90 s to get
        // back.
        let landed = player.video_timing(frame.timestamp).and_then(|timing| timing.arrived);
        if let Some(wait) = landed.and_then(|landed| {
            call.forward
                .record(ticket.peer(), landed, pts_us, path_of(path_generation))
        }) {
            let sender_bps = call.forward.sending_from(&ticket.peer(), last_frame_at);
            crate::health::note_frame_wait(call.id, wait, sender_bps);
        }
        if let Some(step) = abr.frame(last_frame_at, pts_us) {
            pin(&player, &abr, step, call.id);
        }
        // Present against the audio playout clock: hold an early frame up to
        // 250 ms, show a late one now (av.rs). No audio leg = present on arrival.
        match decide(&leg, pts_us) {
            crate::av::Decision::Present => {
                // Anything still held is older than this frame.
                early.clear();
                let turns = quarter_turns(&catalog.borrow());
                present(&call.video, render, target, &frame, turns);
            }
            crate::av::Decision::Wait(due) => {
                early.push_back((frame, due));
                if early.len() > EARLY_MAX {
                    early.pop_front();
                }
            }
        }
    }
    drop(player);
    Ended::Done
}

/// The transport's link sample, for the adaptation policy.
pub(crate) fn link_sample(sample: &iroh_live::media::NetworkSample) -> LinkSample {
    LinkSample {
        rtt: sample.rtt,
        latest_rtt: None,
        recent_min_rtt: None,
        acked: None,
        rtt_var: None,
        min_rtt: sample.min_rtt,
        loss: sample.loss,
        delivery: sample.delivery,
        path_generation: sample.path_generation,
        relayed: sample.relayed,
        send_rate: sample.send_rate,
        throughput: sample.throughput,
    }
}

/// The incoming video rung policy: [`SlideDown`] for a 1:1 call, whose
/// publisher follows this viewer's link with its rate, [`SlideUp`] for a
/// group call, where every rung keeps its configured rate.
enum Abr {
    Up(SlideUp),
    Down(SlideDown),
}

impl Abr {
    fn new(one_to_one: bool, rungs: Vec<Rung>, now: Instant, link: Option<&LinkSample>, hint: Option<&str>) -> Self {
        if one_to_one {
            Abr::Down(SlideDown::new(rungs, now))
        } else {
            Abr::Up(SlideUp::new(rungs, now, link, hint))
        }
    }

    fn rungs(&self) -> &[Rung] {
        match self {
            Abr::Up(abr) => abr.rungs(),
            Abr::Down(abr) => abr.rungs(),
        }
    }

    fn start_reason(&self) -> &'static str {
        match self {
            Abr::Up(abr) => abr.start_reason(),
            Abr::Down(abr) => abr.start_reason(),
        }
    }

    fn name(&self, rung: usize) -> &str {
        match self {
            Abr::Up(abr) => abr.name(rung),
            Abr::Down(abr) => abr.name(rung),
        }
    }

    fn target_name(&self) -> &str {
        match self {
            Abr::Up(abr) => abr.target_name(),
            Abr::Down(abr) => abr.target_name(),
        }
    }

    fn settled_name(&self) -> Option<&str> {
        match self {
            Abr::Up(abr) => abr.settled_name(),
            Abr::Down(abr) => abr.settled_name(),
        }
    }

    fn set_playing(&mut self, name: Option<&str>, now: Instant) {
        match self {
            Abr::Up(abr) => abr.set_playing(name, now),
            Abr::Down(abr) => abr.set_playing(name, now),
        }
    }

    fn frame(&mut self, now: Instant, pts_us: u64) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.frame(now, pts_us),
            Abr::Down(abr) => abr.frame(now, pts_us),
        }
    }

    fn audio_dry(&mut self, now: Instant) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.audio_dry(now),
            Abr::Down(abr) => abr.audio_dry(now),
        }
    }

    /// `network` is the path's state, `sending` the rate the publisher says
    /// it sends at (crate::forward).
    fn tick(&mut self, now: Instant, network: Option<&LinkSample>, sending: Option<u64>) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.tick(now, network),
            Abr::Down(abr) => {
                if let Some(network) = network {
                    abr.set_path(network.path_generation, now);
                }
                abr.tick(now, sending)
            }
        }
    }
}

/// The catalog's video rungs, for the rung policy (which orders them), less
/// those whose picture is too large to show ([`MAX_SIDE`]). A size the
/// catalog leaves out is checked on the decoded frames.
fn ladder(catalog: &Option<Arc<Catalog>>) -> Vec<Rung> {
    catalog.as_ref().map_or_else(Vec::new, |catalog| {
        catalog
            .video
            .renditions
            .iter()
            .filter(|(_, config)| fits(config.coded_width.unwrap_or(0), config.coded_height.unwrap_or(0)))
            .map(|(name, config)| Rung {
                name: name.clone(),
                bitrate: config.bitrate,
            })
            .collect()
    })
}

/// Pins the player to the step's rung.
fn pin(player: &Player, abr: &Abr, step: Step, call: u64) {
    tracing::info!(
        target: "quality",
        call,
        from = abr.name(step.from),
        to = abr.name(step.to),
        reason = step.reason,
        late_ms = step.late.map(|late| late.as_millis() as u64),
        "video rung"
    );
    player.set_rendition(RenditionMode::Pinned(abr.name(step.to).to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text built from a remote's words (a rendition name from their
    /// catalog, an error quoting them) reaches the shell without a panic,
    /// whatever bytes it holds: these getters once `unwrap`ped the C string.
    #[test]
    fn text_getters_survive_a_nul_from_the_remote() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let handle = crate::media::media_call_open(c"nul-text".into());
        let call = lookup(handle).expect("the call");
        {
            let mut info = lock(&call.video.info);
            info.rendition = Some("hi\0gh".into());
            info.frame((1280, 720));
        }
        let summary = crate::media::media_live_summary(handle);
        assert!(summary.to_str().starts_with("high 720p"), "{}", summary.to_str());

        call.video.set_error("catalog: bad rendition \"a\0b\"");
        assert_eq!(media_video_last_error(handle).to_str(), "catalog: bad rendition \"ab\"");
        drop(call);
        crate::media::media_call_close(handle);
        assert_eq!(crate::util::c_text("\0".into()).to_str(), "");
    }

    #[test]
    fn a_settled_start_reads_back_as_the_next_start() {
        let video = CallVideo::new();
        let start = Instant::now();
        assert_eq!(video.settled_start(start), None, "nothing settled");
        *lock(&video.settled_rung) = Some("high".into());
        for secs in 0..20 {
            video.record_sent(start + Duration::from_secs(secs), 600_000);
        }
        let settled = video.settled_start(start + Duration::from_secs(20)).expect("settled");
        let text = serde_json::to_string(&settled).expect("encodes");
        let (back, status) = read_start(&text);
        assert_eq!(status, 0, "{text}");
        assert_eq!(
            back,
            Start {
                v: START_VERSION,
                rung: Some("high".into()),
                bps: Some(600_000)
            }
        );
        let (rung_only, status) = read_start(&format!(r#"{{"v":{START_VERSION},"rung":"low"}}"#));
        assert_eq!((status, rung_only.bps), (0, None), "a rung alone");
    }

    /// A start older logic wrote (none of a version, or another) is
    /// ignored: the call starts fresh, as with no start at all.
    #[test]
    fn a_start_from_older_logic_is_ignored() {
        assert_eq!(read_start(""), (Start::default(), 0), "no start");
        assert_eq!(
            read_start(r#"{"rung":"low","bps":150000}"#),
            (Start::default(), 2),
            "unversioned, as builds before the version wrote it"
        );
        let other = format!(r#"{{"v":{},"rung":"low","bps":150000}}"#, START_VERSION + 1);
        assert_eq!(read_start(&other), (Start::default(), 2), "another version");
        assert_eq!(read_start("not json"), (Start::default(), 2));

        let handle = crate::media::media_call_open(c"test".into());
        let call = lookup(handle).expect("just opened");
        assert_eq!(
            media_video_set_start(handle, c"{\"rung\":\"low\",\"bps\":150000}".into()),
            2
        );
        assert_eq!(call.video.start_bps(), None, "the old rate steers nothing");
        assert_eq!(lock(&call.video.start).rung, None, "nor the old rung");
        drop(call);
        crate::media::media_call_close(handle);
    }

    /// A 1:1 call opens the top rung whatever the last call kept; a group
    /// call still starts where the hint says (2026-12-13: a call that kept
    /// the lowest rung made the next one start blurry).
    #[test]
    fn a_one_to_one_call_opens_the_top_rung_whatever_was_kept() {
        let rungs = || {
            [("low", 200_000), ("medium", 700_000), ("high", 2_000_000)]
                .map(|(name, bps)| Rung {
                    name: name.into(),
                    bitrate: Some(bps),
                })
                .to_vec()
        };
        let now = Instant::now();
        let one_to_one = Abr::new(true, rungs(), now, None, Some("low"));
        assert_eq!((one_to_one.target_name(), one_to_one.start_reason()), ("high", "top"));
        let group = Abr::new(false, rungs(), now, None, Some("low"));
        assert_eq!(group.target_name(), "low");
    }

    /// A 3x2 picture whose pixels are numbered row by row.
    fn numbered() -> Vec<u8> {
        (0u8..6).flat_map(|n| [n, 0, 0, 255]).collect()
    }

    fn numbers(pixels: &[u8]) -> Vec<u8> {
        pixels.chunks(4).map(|px| px[0]).collect()
    }

    #[test]
    fn frames_turn_clockwise_by_quarter_turns() {
        // 0 1 2
        // 3 4 5
        let cases: [(u32, (u32, u32), &[u8]); 4] = [
            (0, (3, 2), &[0, 1, 2, 3, 4, 5]),
            // 3 0
            // 4 1
            // 5 2
            (1, (2, 3), &[3, 0, 4, 1, 5, 2]),
            (2, (3, 2), &[5, 4, 3, 2, 1, 0]),
            // 2 5
            // 1 4
            // 0 3
            (3, (2, 3), &[2, 5, 1, 4, 0, 3]),
        ];
        for (turns, size, expected) in cases {
            let (pixels, width, height) = super::turn_rgba(&numbered(), 3, 2, turns);
            assert_eq!((width, height), size, "{turns} turns");
            assert_eq!(numbers(&pixels), expected, "{turns} turns");
        }
    }

    /// A turn larger than one tile lands every pixel where a plain loop puts it.
    #[test]
    fn a_turn_across_tiles_moves_every_pixel() {
        let (w, h) = (70u32, 45u32);
        let pixels: Vec<u8> = (0..w * h).flat_map(|n| n.to_le_bytes()).collect();
        let (turned, tw, th) = super::turn_rgba(&pixels, w, h, 1);
        assert_eq!((tw, th), (h, w));
        for y in 0..h {
            for x in 0..w {
                let from = ((y * w + x) * 4) as usize;
                let to = ((x * h + (h - 1 - y)) * 4) as usize;
                assert_eq!(turned[to..to + 4], pixels[from..from + 4], "({x}, {y})");
            }
        }
    }

    #[test]
    fn the_catalog_rotation_reads_as_quarter_turns() {
        let with = |rotation: Option<f64>| {
            let mut catalog = Catalog::default();
            catalog.video.rotation = rotation;
            super::quarter_turns(&Some(Arc::new(catalog)))
        };
        assert_eq!(super::quarter_turns(&None), 0);
        assert_eq!(with(None), 0);
        assert_eq!(with(Some(90.0)), 1);
        assert_eq!(with(Some(180.0)), 2);
        assert_eq!(with(Some(270.0)), 3);
        assert_eq!(with(Some(-90.0)), 3);
        assert_eq!(with(Some(f64::NAN)), 0);
    }

    unsafe extern "C" fn ignore_frame(_: *const c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}

    fn last_error(call: u64) -> String {
        media_video_last_error(call).to_str().to_owned()
    }

    /// A 1:1 watch ran once: when the session closed under it, after an
    /// outage the audio leg came back from, the picture stayed gone for the
    /// rest of the call.
    #[test]
    fn a_one_to_one_watch_that_ended_starts_again_until_stopped() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        idfon_core::relay::test_without_relay();
        let call = crate::media::media_call_open(c"video".into());
        assert_eq!(media_video_set_render_cb(call, std::ptr::null(), ignore_frame), 0);
        // Nobody to reach: each run ends by itself.
        let gone = iroh::SecretKey::from_bytes(&[9; 32]).public();
        let ticket = std::ffi::CString::new(BroadcastTicket::at(gone, "gone".try_into().unwrap()).to_string()).unwrap();
        let runs = || WATCH_RUNS.load(Ordering::Relaxed);
        let before = runs();
        assert_eq!(media_video_start(call, ticket.as_c_str().into()).to_str(), "ok");
        let deadline = Instant::now() + Duration::from_secs(20);
        while runs() < before + 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(runs() >= before + 2, "it starts again: {}", last_error(call));
        media_video_stop(call);
        std::thread::sleep(2 * STOP_POLL);
        let stopped = runs();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(runs(), stopped, "and not after the stop");
        media_video_clear_render_cb(call);
        crate::media::media_call_close(call);
    }

    /// A call member's catalog names any size it likes: a rung too large to
    /// show is no rung, and one that says no size is checked as it decodes.
    #[test]
    fn a_picture_too_large_is_not_watched() {
        // Everything our apps send, and 1080p with its padding, either way round.
        for (width, height) in [(720, 1_280), (1_280, 720), (1_088, 1_920), (1_920, 1_088)] {
            assert!(fits(width, height), "{width}x{height}");
        }
        for (width, height) in [(1_921, 16), (16, 1_921), (3_840, 2_160), (7_680, 4_320)] {
            assert!(!fits(width, height), "{width}x{height}");
        }
        let rung = |width: u32, height: u32, bitrate: u64| {
            serde_json::json!({
                "codec": "avc1.42001f", "container": { "kind": "legacy" },
                "codedWidth": width, "codedHeight": height, "bitrate": bitrate,
            })
        };
        let names = |renditions: serde_json::Value| {
            let catalog = serde_json::json!({ "video": { "renditions": renditions } });
            let catalog: Catalog = serde_json::from_value(catalog).expect("a catalog");
            let rungs = ladder(&Some(Arc::new(catalog)));
            rungs.into_iter().map(|rung| rung.name).collect::<Vec<_>>()
        };
        let mut offered = serde_json::json!({
            "low": rung(360, 640, 200_000),
            "high": rung(1_088, 1_920, 2_000_000),
            "huge": rung(7_680, 4_320, 100_000),
        });
        assert_eq!(names(offered.clone()), ["high", "low"], "not the one that is too large");
        offered["unsaid"] = serde_json::json!({ "codec": "avc1.42001f", "container": { "kind": "legacy" } });
        assert_eq!(names(offered), ["high", "low", "unsaid"]);
        let only = serde_json::json!({ "huge": rung(7_680, 4_320, 100_000) });
        assert!(
            names(only).is_empty(),
            "nothing to show: the watch waits, as with no camera"
        );
    }

    /// No renderer, no watch: the empty string says it did not start and the
    /// error names the call the shell is missing (there is no disk fallback).
    #[test]
    fn video_start_needs_a_renderer() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = crate::media::media_call_open(c"video".into());
        assert_eq!(media_video_start(call, c"not-a-ticket".into()).to_str(), "");
        assert!(
            last_error(call).contains("media_video_set_render_cb"),
            "{}",
            last_error(call)
        );

        assert_eq!(media_video_set_render_cb(call, std::ptr::null(), ignore_frame), 0);
        assert_eq!(media_video_start(call, c"not-a-ticket".into()).to_str(), "");
        assert!(
            last_error(call).starts_with("ticket parse failed"),
            "{}",
            last_error(call)
        );
        media_video_clear_render_cb(call);
        let watch = lookup(call).expect("open call").video.watch.lock().unwrap().is_none();
        assert!(watch, "a refused start leaves no watch");
        crate::media::media_call_close(call);
        // Closed: the handle is stale, and every video entry says so harmlessly.
        assert_eq!(media_video_set_render_cb(call, std::ptr::null(), ignore_frame), 1);
        assert_eq!(media_video_start(call, c"not-a-ticket".into()).to_str(), "");
        assert_eq!(last_error(call), STALE_HANDLE);
        media_video_stop(call);
        media_video_clear_render_cb(call);
    }

    /// Any video section a call member can publish (crates/idfon-stress).
    #[test]
    fn any_video_offer() {
        let offer = serde_json::json!({ "video": { "rotation": 90.0, "renditions": {
            "low": { "codec": "avc1.42001f", "container": { "kind": "legacy" },
                "codedWidth": 360, "codedHeight": 640, "bitrate": 200_000 },
            "tile": { "codec": "avc1.42001f", "container": { "kind": "legacy" } },
        }}});
        idfon_stress::text("video catalogs", &[&offer.to_string()], |text| {
            let Ok(catalog) = serde_json::from_str::<Catalog>(text) else {
                return;
            };
            let catalog = Some(Arc::new(catalog));
            assert!(super::quarter_turns(&catalog) < 4);
            let rungs = ladder(&catalog);
            for focus in [false, true] {
                let watched = super::member_ladder(rungs.clone(), focus);
                assert_eq!(watched.is_empty(), rungs.is_empty());
            }
        });
        idfon_stress::rounds("picture turns", |rng| {
            let (width, height) = (rng.below(70) as u32, rng.below(70) as u32);
            let pixels = vec![7u8; (width * height * 4) as usize];
            let (turned, _, _) = super::turn_rgba(&pixels, width, height, rng.bits() as u32);
            assert_eq!(turned, pixels);
        });
    }
}

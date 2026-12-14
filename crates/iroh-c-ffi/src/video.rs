//! Current decoded-video FFI bridge: each call's incoming video.
//!
//! A call (crate::media::MediaCall) watches at most one peer video
//! (`media_video_start`) and hands its frames to the call's own renderer
//! (`media_video_set_render_cb`). Health reads the process-wide counters
//! below: frames presented and the newest frame any call presented.

use iroh_live::media::{Catalog, Player, PlayerConfig, RenditionMode, SubscriptionExt as _, IMMEDIATE_LATENCY};
use iroh_live::{BroadcastTicket, Reach};
use safer_ffi::prelude::*;
use std::{
    collections::VecDeque,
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
use idfon_adapt::video_rate::RateMemory;
use idfon_adapt::video_rung::{Rung, SlideUp, Step};
use idfon_adapt::LinkSample;
use serde::{Deserialize, Serialize};

static VIDEO_FRAMES_PRESENTED: AtomicU64 = AtomicU64::new(0);
/// The newest frame any call presented, and its rendition, for health.
static VIDEO_LAST_FRAME_AT: Mutex<Option<Instant>> = Mutex::new(None);
static VIDEO_RENDITION: Mutex<Option<String>> = Mutex::new(None);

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
}

/// Where a call's video settled, and where the next call with the same
/// contact on the same network starts: the rung their video played on and
/// the rate ours went out at. The shell keeps it as it comes
/// (`media_video_settled_start`, `media_video_set_start`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Start {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rung: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bps: Option<u64>,
}

impl CallVideo {
    pub(crate) const fn new() -> Self {
        Self {
            watch: Mutex::new(None),
            render: Mutex::new(None),
            error: Mutex::new(String::new()),
            info: Mutex::new(VideoInfo::new()),
            start: Mutex::new(Start { rung: None, bps: None }),
            settled_rung: Mutex::new(None),
            sent: Mutex::new(RateMemory::new()),
        }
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
        let start = Start {
            rung: lock(&self.settled_rung).clone(),
            bps: lock(&self.sent).settled(now),
        };
        (start != Start::default()).then_some(start)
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

pub(crate) fn frames_presented() -> u64 {
    VIDEO_FRAMES_PRESENTED.load(Ordering::Relaxed)
}

pub(crate) fn current_rendition() -> Option<String> {
    lock(&VIDEO_RENDITION).clone()
}

pub(crate) fn last_frame_age_ms() -> Option<u64> {
    lock(&VIDEO_LAST_FRAME_AT)
        .as_ref()
        .map(|last| last.elapsed().as_millis() as u64)
}

fn present(render: &CallbackRender, video: &CallVideo, frame: &VideoFrame, turns: u32) {
    render.present(frame, turns);
    record_presented_frame(video, (frame.surface.width(), frame.surface.height()));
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

fn record_presented_frame(video: &CallVideo, size: (u32, u32)) {
    lock(&video.info).frame(size);
    VIDEO_FRAMES_PRESENTED.fetch_add(1, Ordering::Relaxed);
    *lock(&VIDEO_LAST_FRAME_AT) = Some(Instant::now());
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
        runtime.block_on(video_loop(call, ticket, render, stop));
    });
    "ok".to_owned().try_into().unwrap()
}

/// Where the call's video starts: what `media_video_settled_start` returned
/// at the end of the last call with this contact on this network. Set it
/// before `media_video_start` and `media_live_start`. Empty clears it.
/// Returns 0, 1 for an unknown call, or 2 for a value it cannot read (which
/// clears it).
#[ffi_export]
pub fn media_video_set_start(call: u64, start: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let text = start.to_str();
    let parsed = if text.is_empty() {
        Ok(Start::default())
    } else {
        serde_json::from_str(text)
    };
    let (start, status) = match parsed {
        Ok(start) => (start, 0),
        Err(_) => (Start::default(), 2),
    };
    *lock(&call.video.start) = start;
    status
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

/// Stop `call`'s video watch: its loop sees the flag within [`STOP_POLL`],
/// clears the picture, and lets the plane go.
pub(crate) fn stop(call: &MediaCall) {
    *lock(&VIDEO_RENDITION) = None;
    *lock(&VIDEO_LAST_FRAME_AT) = None;
    lock(&call.video.info).last_frame_at = None;
    if let Some(watch) = lock(&call.video.watch).take() {
        watch.store(true, Ordering::Relaxed);
    }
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
    fn present(&self, frame: &VideoFrame, turns: u32) {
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

async fn video_loop(call: Arc<MediaCall>, ticket: BroadcastTicket, render: CallbackRender, stop: Arc<AtomicBool>) {
    // The shared media plane's node: the audio leg's subscription already
    // holds a session to this peer, so the video subscription rides it. The
    // loop holds the plane until it ends.
    let session = match crate::media::plane(&call.identity()).await {
        Ok(session) => session,
        Err(error) => {
            call.video.set_error(format!("live init failed: {error:#}"));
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
                call.video.set_error(format!("video subscribe failed: {error}"));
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
    // The publisher registers its video rendition only once the first camera
    // frame reaches the encoder, and a mic-first call may not switch the camera
    // on for a while. The first catalog is therefore audio-only or empty; wait
    // for a rendition instead of failing on that snapshot.
    let mut catalog = remote.catalog();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if catalog
            .borrow()
            .as_ref()
            .is_some_and(|catalog| !catalog.video.renditions.is_empty())
        {
            break;
        }
        let _ = tokio::time::timeout(STOP_POLL, catalog.changed()).await;
    }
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
    // call opens the top rung whatever the last one settled on.
    let link = subscription.serving_link().map(|link| link_sample(&link.sample));
    let hint = lock(&call.video.start).rung.clone();
    let one_to_one = !call.is_group_peer(&ticket.peer());
    let mut abr = Abr::new(
        one_to_one,
        ladder(&catalog.borrow_and_update()),
        Instant::now(),
        link.as_ref(),
        hint.as_deref(),
    );
    tracing::info!(
        target: "quality",
        call = call.id,
        rung = abr.target_name(),
        reason = abr.start_reason(),
        "video rung start"
    );
    let config = PlayerConfig::default()
        .with_latency(IMMEDIATE_LATENCY)
        .with_rendition(RenditionMode::Pinned(abr.target_name().to_owned()));
    let player = match remote.play(config) {
        Ok(player) => player,
        Err(error) => {
            call.video.set_error(format!("video player failed: {error}"));
            return;
        }
    };
    let status = player.status();
    // Admission must measure the video leg's actual delivery, not only audio
    // goodput; attach this subscription after the audio leg so it is sampled.
    if let Some(peer_session) = subscription.session() {
        crate::health::attach_video(
            call.id,
            &session.endpoint,
            peer_session.connection(),
            crate::health::signals_of(&subscription),
        );
    }
    let mut frames = player.video_frames();
    let mut stop_poll = tokio::time::interval(STOP_POLL);
    // WARNING: Regression Zone. Never await anything in this loop except
    // through the select below. `VideoFrames::next` is a latest-frame slot: a
    // loop that slept on one frame (the A/V wait) lost the frames behind it,
    // and calls rendered 10-15 fps instead of 30 for two weeks (fixed
    // 2026-12-02). Early frames wait in `early` while the loop keeps reading.
    // Check with `scripts/video-pair.sh`: 30 fps on both sides.
    let mut early: VecDeque<(Arc<VideoFrame>, Instant)> = VecDeque::new();
    let mut audio_dry_seen = call.audio_dry.load(Ordering::Relaxed);
    let mut last_frame_at = Instant::now();
    let mut cleared = false;
    while !stop.load(Ordering::Relaxed) {
        let next_due = early.front().map(|(_, due)| tokio::time::Instant::from_std(*due));
        let frame = tokio::select! {
            _ = stop_poll.tick() => {
                if stop.load(Ordering::Relaxed) { break; }
                let now = Instant::now();
                // WARNING: Regression Zone. Idle is measured from the last
                // frame, never with a timeout built per pass: this branch runs
                // every 100 ms, so a per-pass timeout restarts before it fires
                // and a silent track never cleared the picture.
                if !cleared && now.duration_since(last_frame_at) >= FRAME_IDLE {
                    early.clear();
                    render.clear();
                    cleared = true;
                }
                if catalog.has_changed().unwrap_or(false) {
                    let link = player.stats().network.as_ref().map(link_sample);
                    let next = Abr::new(
                        one_to_one,
                        ladder(&catalog.borrow_and_update()),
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
                // Voice first: audio that ran dry undoes a climb on trial
                // (SlideUp) or, repeated, drops the top rung (SlideDown).
                let audio_dry = call.audio_dry.load(Ordering::Relaxed);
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
                if let Some(settled) = abr.settled_name() {
                    let mut kept = lock(&call.video.settled_rung);
                    if kept.as_deref() != Some(settled) {
                        *kept = Some(settled.to_owned());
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
                    present(&render, &call.video, &frame, turns);
                }
                continue;
            }
            // Cancel-safe, so the other branches can win without losing a frame.
            frame = frames.next() => match frame {
                Some(frame) => frame,
                None => break,
            }
        };
        last_frame_at = Instant::now();
        cleared = false;
        let (rendition, decoder) = {
            let status = status.borrow();
            (status.rendition.clone(), status.decoder.clone())
        };
        *lock(&VIDEO_RENDITION) = rendition.clone();
        abr.set_playing(rendition.as_deref(), last_frame_at);
        {
            let mut info = lock(&call.video.info);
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
            info.decoder = decoder;
        }
        let pts_us = frame.timestamp.as_micros().unwrap_or(0) as u64;
        if let Some(wait) = call.forward.record(ticket.peer(), last_frame_at, pts_us) {
            let sender_bps = call.forward.sending_from(&ticket.peer(), last_frame_at);
            crate::health::note_frame_wait(call.id, wait, sender_bps);
        }
        if let Some(step) = abr.frame(last_frame_at, pts_us) {
            pin(&player, &abr, step, call.id);
        }
        // Present against the audio playout clock: hold an early frame up to
        // 250 ms, show a late one now (av.rs). No audio leg = present on arrival.
        match call.av.decide(pts_us) {
            crate::av::Decision::Present => {
                // Anything still held is older than this frame.
                early.clear();
                let turns = quarter_turns(&catalog.borrow());
                present(&render, &call.video, &frame, turns);
            }
            crate::av::Decision::Wait(due) => {
                early.push_back((frame, due));
                if early.len() > EARLY_MAX {
                    early.pop_front();
                }
            }
        }
    }
    // Track ended or the session stopped: nothing is live any more.
    render.clear();
    drop(player);
    drop(subscription);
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
            Abr::Down(abr) => abr.tick(now, sending),
        }
    }
}

/// The catalog's video rungs, for the rung policy (which orders them).
fn ladder(catalog: &Option<Arc<Catalog>>) -> Vec<Rung> {
    catalog.as_ref().map_or_else(Vec::new, |catalog| {
        catalog
            .video
            .renditions
            .iter()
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
        let back: Start = serde_json::from_str(&text).expect("decodes");
        assert_eq!(
            back,
            Start {
                rung: Some("high".into()),
                bps: Some(600_000)
            }
        );
        let rung_only: Start = serde_json::from_str(r#"{"rung":"low"}"#).expect("a rung alone");
        assert_eq!(rung_only.bps, None);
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
}

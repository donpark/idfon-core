//! Current decoded-video FFI bridge: each call's incoming video.
//!
//! A call (crate::media::MediaCall) watches at most one peer video
//! (`media_video_start`) and hands its frames to the call's own renderer
//! (`media_video_set_render_cb`). Health reads the process-wide counters
//! below: frames presented and the newest frame any call presented.

use iroh_live::media::{PlayerConfig, SubscriptionExt as _, IMMEDIATE_LATENCY};
use iroh_live::{BroadcastTicket, Reach};
use safer_ffi::prelude::*;
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use moq_video::Frame as VideoFrame;

use crate::media::{lookup, MediaCall, STALE_HANDLE};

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
}

impl CallVideo {
    pub(crate) const fn new() -> Self {
        Self {
            watch: Mutex::new(None),
            render: Mutex::new(None),
            error: Mutex::new(String::new()),
            info: Mutex::new(VideoInfo::new()),
        }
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
    pub width: u32,
    pub height: u32,
    pub fps: Option<f32>,
    pub hardware: Option<bool>,
    pub bitrate: Option<u64>,
}

/// The call's incoming video for its status line, while frames are arriving.
pub(crate) fn incoming_video(video: &CallVideo) -> Option<IncomingVideo> {
    let info = lock(&video.info);
    if info.last_frame_at.is_none_or(|at| at.elapsed() > Duration::from_secs(2)) {
        return None;
    }
    let (width, height) = info.size?;
    Some(IncomingVideo {
        rendition: info.rendition.clone(),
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
        call.video.set_error("no video renderer: call media_video_set_render_cb first");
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

/// Why the call's video watch failed; empty when it did not. For a stale
/// handle, says so.
#[ffi_export]
pub fn media_video_last_error(call: u64) -> char_p::Box {
    let error = match lookup(call) {
        Some(call) => lock(&call.video.error).clone(),
        None => STALE_HANDLE.to_string(),
    };
    error.try_into().unwrap()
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
    fn present(&self, frame: &VideoFrame) {
        let Ok(rgba) = frame.surface.to_rgba(&moq_video::convert::Config::default()) else {
            return;
        };
        let data = rgba.data();
        let pts_ms = frame.timestamp.as_millis().unwrap_or(0) as u64;
        unsafe {
            (self.cb)(
                self.ctx as *const c_void,
                data.as_ptr(),
                data.len(),
                rgba.width(),
                rgba.height(),
                pts_ms,
            );
        }
    }

    /// No live frames are available any more (peer camera off / track ended).
    fn clear(&self) {
        unsafe { (self.cb)(self.ctx as *const c_void, std::ptr::null(), 0, 0, 0, 0) };
    }
}

async fn video_loop(
    call: Arc<MediaCall>,
    ticket: BroadcastTicket,
    render: CallbackRender,
    stop: Arc<AtomicBool>,
) {
    // The shared media plane's node: the audio leg's subscription already
    // holds a session to this peer, so the video subscription rides it. The
    // loop holds the plane until it ends.
    let session = match crate::media::plane().await {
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
    // The player picks and adapts the rendition from the serving link (upstream
    // `moq-ext-adaptive`, which replaces the hand-picked middle rung). Audio
    // stays with the audio leg; video presents on arrival here and against the
    // audio playout clock below (av.rs).
    let player = match remote.play(PlayerConfig::default().with_latency(IMMEDIATE_LATENCY)) {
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
    while !stop.load(Ordering::Relaxed) {
        // `VideoFrames::next` is a cancel-safe latest-frame slot, so bounding it
        // keeps hangup prompt and lets an idle track clear the picture.
        let frame = tokio::select! {
            _ = stop_poll.tick() => {
                if stop.load(Ordering::Relaxed) { break; }
                continue;
            }
            frame = tokio::time::timeout(FRAME_IDLE, frames.next()) => match frame {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    render.clear();
                    continue;
                }
            }
        };
        let (rendition, decoder) = {
            let status = status.borrow();
            (status.rendition.clone(), status.decoder.clone())
        };
        *lock(&VIDEO_RENDITION) = rendition.clone();
        {
            let mut info = lock(&call.video.info);
            if info.rendition != rendition {
                info.bitrate = rendition.as_ref().and_then(|name| {
                    remote
                        .catalog()
                        .borrow()
                        .as_ref()
                        .and_then(|catalog| catalog.video.renditions.get(name))
                        .and_then(|config| config.bitrate)
                });
                info.rendition = rendition;
            }
            info.decoder = decoder;
        }
        let size = (frame.surface.width(), frame.surface.height());
        let pts_us = frame.timestamp.as_micros().unwrap_or(0) as u64;
        // Present against the audio playout clock: wait out an early frame,
        // drop one too late to show (av.rs). No audio leg = present on arrival.
        match call.av.decide(pts_us) {
            crate::av::Decision::Present => {
                render.present(&frame);
                record_presented_frame(&call.video, size);
            }
            crate::av::Decision::Wait(due) => {
                tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                render.present(&frame);
                record_presented_frame(&call.video, size);
            }
            crate::av::Decision::Drop => {}
        }
    }
    // Track ended or the session stopped: nothing is live any more.
    render.clear();
    drop(player);
    drop(subscription);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(last_error(call).contains("media_video_set_render_cb"), "{}", last_error(call));

        assert_eq!(media_video_set_render_cb(call, std::ptr::null(), ignore_frame), 0);
        assert_eq!(media_video_start(call, c"not-a-ticket".into()).to_str(), "");
        assert!(last_error(call).starts_with("ticket parse failed"), "{}", last_error(call));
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

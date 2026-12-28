//! One side of a headless two-way 1:1 video call over the FFI the apps use.
//!
//! Run two of these (`--name a` and `--name b`) with the same `--dir`. Each
//! opens a call handle, publishes audio and video as the iOS `VideoCall` does
//! (`media_live_start_with_profile`, `media_live_set_video_enabled`), writes its
//! ticket and address to `<dir>/<name>.json`, waits for the other's, then
//! watches its video (`media_video_start`) and subscribes to its audio
//! (`media_live_subscribe_with_addrs`); `b` subscribes 300 ms after `a`, over
//! the session `a` dialed, as the second phone in a real call does. A
//! synthetic 720x1280 camera pushes 30 fps: by default a drifting gradient with a moving noise patch, whose
//! keyframes come out 4-8x smaller than a real camera's; with `--content
//! <file>`, raw 720x1280 BGRA frames from a file (real footage, played forward
//! then back so the loop never cuts; `scripts/video-pair.sh` says how to make
//! one).
//!
//! ```text
//! video_pair --name a --dir <dir> --seconds 30 [--camera-at 0] [--camera-off FROM:TO] [--loopback]
//!     [--content <file>] [--audio liquid] [--still EVERY:LASTS] [--gaps EVERY:MS]
//! ```
//!
//! `--camera-off FROM:TO` turns the camera off FROM seconds in and back on at
//! TO, as a phone's goes off when its user turns it off or leaves the app
//! (iOS stops the camera in the background); FROM 0 starts the call with it
//! off.
//!
//! `--still EVERY:LASTS` holds the picture still for LASTS seconds of every
//! EVERY, from EVERY in: the camera sends the same frame, as a phone set down
//! or between the two cameras of a flip, and the encoder sends little.
//!
//! `--gaps EVERY:MS` stops the frames for MS milliseconds every EVERY
//! seconds, from EVERY in, as a camera flip rebuilds the capture session
//! (three flips lost about 1 s of frames in 6 s on a real call).
//!
//! Audio is Opus at 48 kHz, or with `--audio liquid` a stand-in for
//! LiquidCodec at 24 kHz ([`liquid_stand_in`]).
//!
//! Prints one JSON line: rendered frames per second in 5 s windows, and the
//! health record's frame age, rendition, path and throughput timeline.
//!
//! Run it through `scripts/video-pair.sh`, which homes both sides on a local
//! relay (optionally rate-limited). Run bare, it needs a relay set
//! (`IDFON_RELAY_URLS`, docs/relay-config.md); there is no default relay.

use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh_c_ffi::media;
use iroh_c_ffi::video;

const WIDTH: u32 = 720;
const HEIGHT: u32 = 1_280;

/// Arrival wall clock (ms) and pts (ms) of each rendered frame.
static FRAMES: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
/// How many frames rendered at each width x height.
static SHAPES: Mutex<std::collections::BTreeMap<String, u64>> = Mutex::new(std::collections::BTreeMap::new());

fn wall_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

unsafe extern "C" fn render(
    _: *const std::ffi::c_void,
    _: *const u8,
    len: usize,
    width: u32,
    height: u32,
    pts_ms: u64,
) {
    if len > 0 {
        FRAMES.lock().unwrap().push((wall_ms(), pts_ms));
        *SHAPES.lock().unwrap().entry(format!("{width}x{height}")).or_default() += 1;
    }
}

unsafe extern "C" fn drop_audio(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}

struct Args {
    name: String,
    dir: PathBuf,
    seconds: u64,
    camera_at: u64,
    /// `--camera-off FROM:TO`: the camera off from FROM to TO seconds in.
    camera_off: Option<(u64, u64)>,
    /// `--still EVERY:LASTS`: the picture still LASTS seconds of every EVERY.
    still: Option<(u64, u64)>,
    /// `--gaps EVERY:MS`: no frames for MS milliseconds of every EVERY seconds.
    gaps: Option<(u64, u64)>,
    loopback: bool,
    /// `--content <file>`: real footage in place of the gradient.
    clip: Option<PathBuf>,
    /// `--audio liquid`: [`liquid_stand_in`] in place of Opus.
    liquid: bool,
    /// `--rotate DEG`: halfway through, say the camera turned DEG clockwise
    /// (`media_video_set_rotation`), as a phone held sideways does.
    rotate: Option<u32>,
    /// `--start JSON`: where the last call with this peer settled
    /// (`media_video_set_start`, e.g. `{"rung":"low","bps":125000}`), as an
    /// app keeps it per contact and network.
    start: Option<String>,
}

fn args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut args = Args {
        name: String::new(),
        dir: PathBuf::new(),
        seconds: 30,
        camera_at: 0,
        camera_off: None,
        still: None,
        gaps: None,
        loopback: false,
        clip: None,
        liquid: false,
        rotate: None,
        start: None,
    };
    while let Some(flag) = it.next() {
        if flag == "--loopback" {
            args.loopback = true;
            continue;
        }
        let value = it.next().unwrap_or_default();
        match flag.as_str() {
            "--name" => args.name = value,
            "--dir" => args.dir = value.into(),
            "--seconds" => args.seconds = value.parse().unwrap(),
            "--camera-at" => args.camera_at = value.parse().unwrap(),
            "--camera-off" => {
                let (from, to) = value.split_once(':').expect("--camera-off FROM:TO");
                args.camera_off = Some((from.parse().unwrap(), to.parse().unwrap()));
            }
            "--still" => {
                let (every, lasts) = value.split_once(':').expect("--still EVERY:LASTS");
                args.still = Some((every.parse().unwrap(), lasts.parse().unwrap()));
            }
            "--gaps" => {
                let (every, ms) = value.split_once(':').expect("--gaps EVERY:MS");
                args.gaps = Some((every.parse().unwrap(), ms.parse().unwrap()));
            }
            "--rotate" => args.rotate = Some(value.parse().unwrap()),
            "--start" => args.start = Some(value),
            "--content" => args.clip = (value != "gradient").then(|| value.into()),
            "--audio" => {
                args.liquid = match value.as_str() {
                    "liquid" => true,
                    "opus" => false,
                    other => panic!("unknown audio {other}: opus or liquid"),
                }
            }
            other => panic!("unknown flag {other}"),
        }
    }
    assert!(
        !args.name.is_empty() && !args.dir.as_os_str().is_empty(),
        "--name and --dir are required"
    );
    args
}

fn with_loopback(addr: &str) -> String {
    let mut value: serde_json::Value = serde_json::from_str(addr).expect("endpoint addr JSON");
    let addrs = value["addrs"].as_array_mut().expect("addrs");
    let ports: std::collections::BTreeSet<String> = addrs
        .iter()
        .filter_map(|a| a["Ip"].as_str())
        .filter_map(|ip| ip.rsplit_once(':').map(|(_, port)| port.to_string()))
        .collect();
    for port in ports {
        addrs.push(serde_json::json!({ "Ip": format!("127.0.0.1:{port}") }));
    }
    value.to_string()
}

fn take(ptr: safer_ffi::prelude::char_p::Box) -> String {
    ptr.to_str().to_string()
}

/// xorshift noise, wide enough that a moving window of it never repeats soon.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// Raw 720x1280 BGRA frames from a file, played forward then back, so the loop
/// never cuts (a cut is a keyframe's worth of change no camera makes).
struct Clip {
    file: std::fs::File,
    frames: u64,
}

impl Clip {
    fn open(path: &std::path::Path) -> Self {
        let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let frames = file.metadata().unwrap().len() / (WIDTH as u64 * HEIGHT as u64 * 4);
        assert!(frames >= 2, "{}: not raw 720x1280 BGRA frames", path.display());
        Self { file, frames }
    }

    fn draw(&self, n: u64, frame: &mut [u8]) {
        use std::os::unix::fs::FileExt as _;
        let period = 2 * (self.frames - 1);
        let k = n % period;
        let index = if k < self.frames { k } else { period - k };
        self.file.read_exact_at(frame, index * frame.len() as u64).unwrap();
    }
}

/// `--audio liquid`: a stand-in for LiquidCodec, registered as the apps register
/// the real one (`media_liquid_register`). The real codec runs on Core ML in the
/// apps, so this harness cannot load it. The stand-in writes packets the size of
/// LiquidCodec's (17 bytes per 80 ms frame plus copies of the three before it:
/// 68 bytes, 6.8 kbps) and decodes each to 80 ms of tone, so the transport, the
/// 80 ms framing, the 120 ms playout floor and moq-audio's count of frames
/// rebuilt from copies behave as in a LiquidCodec call. The sound does not.
mod liquid_stand_in {
    use std::ffi::c_void;

    /// One frame's codes.
    const FRAME_BYTES: usize = 17;
    /// Copies of earlier frames a packet carries, as `PacketCopies.calls` in
    /// swift/liquid-swift.
    const COPIES: usize = 3;
    /// 80 ms at 24 kHz.
    const FRAME: usize = 1_920;

    pub fn register() {
        iroh_c_ffi::liquid::media_liquid_register(
            std::ptr::null(),
            open,
            encode,
            free,
            open,
            decode,
            recover,
            free,
            ((1 + COPIES) * FRAME_BYTES * 8 * 1000 / 80) as u32,
        );
    }

    /// A stream's state: the frames it has handled.
    unsafe extern "C" fn open(_ctx: *const c_void) -> *const c_void {
        Box::into_raw(Box::new(0u64)).cast()
    }

    unsafe extern "C" fn free(stream: *const c_void) {
        drop(unsafe { Box::from_raw(stream as *mut u64) });
    }

    unsafe extern "C" fn encode(
        stream: *const c_void,
        _pcm: *const f32,
        _frames: usize,
        out: *mut u8,
        cap: usize,
    ) -> i32 {
        let count = unsafe { &mut *(stream as *mut u64) };
        // A stream's first packets carry copies of the frames there are.
        let len = FRAME_BYTES * (1 + COPIES.min(*count as usize));
        if cap < len {
            return -1;
        }
        let packet = unsafe { std::slice::from_raw_parts_mut(out, len) };
        packet.fill(0);
        packet[..8].copy_from_slice(&count.to_le_bytes());
        *count += 1;
        len as i32
    }

    unsafe extern "C" fn decode(
        stream: *const c_void,
        _packet: *const u8,
        _len: usize,
        out: *mut f32,
        cap: usize,
    ) -> i32 {
        unsafe { tone(stream, out, cap) }
    }

    unsafe extern "C" fn recover(
        stream: *const c_void,
        _next: *const u8,
        _next_len: usize,
        _frames_to_next: u32,
        out: *mut f32,
        cap: usize,
    ) -> i32 {
        unsafe { tone(stream, out, cap) }
    }

    /// 80 ms of a 440 Hz tone, continuing the stream's phase.
    unsafe fn tone(stream: *const c_void, out: *mut f32, cap: usize) -> i32 {
        if cap < FRAME {
            return -1;
        }
        let count = unsafe { &mut *(stream as *mut u64) };
        let pcm = unsafe { std::slice::from_raw_parts_mut(out, FRAME) };
        for (i, sample) in pcm.iter_mut().enumerate() {
            let n = *count as usize * FRAME + i;
            *sample = (std::f32::consts::TAU * 440.0 * n as f32 / 24_000.0).sin() * 0.2;
        }
        *count += 1;
        FRAME as i32
    }
}

fn main() {
    idfon_telemetry::init("video_pair", "info");
    let args = args();
    std::fs::create_dir_all(&args.dir).unwrap();
    media::media_audio_set_playback_cb(std::ptr::null(), drop_audio);
    // Phone-shaped frames on any host, so a Mac run encodes what a phone does.
    media::media_video_set_camera_shape(WIDTH, HEIGHT);

    let call_id = CString::new("video-pair").unwrap();
    let call = media::media_call_open(call_id.as_c_str().into());
    if let Some(start) = &args.start {
        let start = CString::new(start.as_str()).unwrap();
        assert_eq!(
            video::media_video_set_start(call, start.as_c_str().into()),
            0,
            "--start: unreadable"
        );
    }
    let source = CString::new("push").unwrap();
    if args.liquid {
        liquid_stand_in::register();
    }
    let (codec, rate) = if args.liquid {
        ("liquid", 24_000)
    } else {
        ("opus", 48_000)
    };
    let codec = CString::new(codec).unwrap();
    let published_wall_ms = wall_ms();
    let ticket = take(media::media_live_start_with_profile(
        call,
        1,
        1,
        source.as_c_str().into(),
        codec.as_c_str().into(),
        rate,
        1,
    ));
    assert!(
        !ticket.is_empty(),
        "publish failed: {}",
        take(media::media_live_last_error(call))
    );
    let camera_on = {
        let (camera_at, off) = (Duration::from_secs(args.camera_at), args.camera_off);
        move |elapsed: Duration| {
            elapsed >= camera_at
                && off
                    .is_none_or(|(from, to)| elapsed < Duration::from_secs(from) || elapsed >= Duration::from_secs(to))
        }
    };
    if !camera_on(Duration::ZERO) {
        // A video publish starts with the camera on; this side turns it on later.
        media::media_live_set_video_enabled(call, 0);
    }
    let addr = take(media::media_live_endpoint_addr(call));
    // Test binaries get no LAN under macOS Local Network Privacy, and iroh
    // advertises no loopback address: add one per bound port, so the pair has
    // a direct path besides the relay.
    let addr = if args.loopback { with_loopback(&addr) } else { addr };
    let mine = serde_json::json!({ "ticket": ticket, "addr": addr, "published_wall_ms": published_wall_ms });
    let tmp = args.dir.join(format!("{}.tmp", args.name));
    std::fs::write(&tmp, mine.to_string()).unwrap();
    std::fs::rename(&tmp, args.dir.join(format!("{}.json", args.name))).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let audio = {
        let stop = stop.clone();
        let rate = rate as usize;
        std::thread::spawn(move || {
            let mut n = 0usize;
            while !stop.load(Ordering::Relaxed) {
                // Talk spurts: 2.5 s of tone, 1.5 s of silence, so the voice
                // encode withholds silence and declares pauses as it does for
                // a person (a tone that never stops hid every pause path).
                let talking = n % (4 * rate) < 5 * rate / 2;
                let frame: Vec<f32> = (0..rate / 50)
                    .map(|i| {
                        if talking {
                            (2.0 * std::f32::consts::PI * 440.0 * (n + i) as f32 / rate as f32).sin() * 0.2
                        } else {
                            0.0
                        }
                    })
                    .collect();
                unsafe { media::media_audio_push_frames(frame.as_ptr(), frame.len(), 1) };
                n += frame.len();
                let due = started + Duration::from_micros(n as u64 * 1_000_000 / rate as u64);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
    };
    let camera = {
        let stop = stop.clone();
        let clip = args.clip.as_deref().map(Clip::open);
        let (still, gaps) = (args.still, args.gaps);
        std::thread::spawn(move || {
            // Without a clip: a smooth gradient that drifts, with a moving
            // 192x192 noise patch.
            let (w, h) = (WIDTH as usize, HEIGHT as usize);
            let pool = if clip.is_none() { noise(w * h * 4) } else { Vec::new() };
            let mut frame = vec![0u8; w * h * 4];
            let mut enabled = camera_on(Duration::ZERO);
            let mut n = 0u64;
            // A still picture is not drawn again once there is one.
            let mut drawn = false;
            while !stop.load(Ordering::Relaxed) {
                if camera_on(started.elapsed()) != enabled {
                    enabled = !enabled;
                    media::media_live_set_video_enabled(call, enabled as u8);
                }
                let secs = started.elapsed().as_secs();
                let held = still.is_some_and(|(every, lasts)| every > 0 && secs >= every && secs % every < lasts);
                if held && drawn {
                    // The same frame again.
                } else if let Some(clip) = &clip {
                    clip.draw(n, &mut frame);
                } else {
                    let shift = n as usize * 2;
                    for y in 0..h {
                        let row = &mut frame[y * w * 4..(y + 1) * w * 4];
                        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            px[0] = ((x + shift) / 3) as u8;
                            px[1] = ((y + shift) / 5) as u8;
                            px[2] = ((x + y) / 7) as u8;
                            px[3] = 255;
                        }
                    }
                    let (px, py) = ((n as usize * 7) % (w - 192), (n as usize * 11) % (h - 192));
                    for y in 0..192 {
                        let src = ((y * 191 + n as usize * 4099) % (h - 1)) * w * 4;
                        let dst = ((py + y) * w + px) * 4;
                        frame[dst..dst + 192 * 4].copy_from_slice(&pool[src..src + 192 * 4]);
                    }
                }
                drawn = true;
                let pts_ms = started.elapsed().as_millis() as u64;
                let gap = gaps.is_some_and(|(every, ms)| {
                    let every = every * 1_000;
                    every > 0 && pts_ms >= every && pts_ms % every < ms
                });
                if !gap {
                    unsafe { media::media_video_push_frame(frame.as_ptr(), frame.len(), WIDTH, HEIGHT, pts_ms, 0) };
                }
                n += 1;
                let due = started + Duration::from_micros(n * 1_000_000 / 30);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
    };

    let other = if args.name == "a" { "b" } else { "a" };
    let peer_file = args.dir.join(format!("{other}.json"));
    let peer: serde_json::Value = loop {
        if let Ok(text) = std::fs::read_to_string(&peer_file) {
            if let Ok(value) = serde_json::from_str(&text) {
                break value;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let peer_ticket = CString::new(peer["ticket"].as_str().unwrap()).unwrap();
    let peer_addr = CString::new(peer["addr"].as_str().unwrap()).unwrap();

    // A real call staggers the two subscriptions: one phone dials, and the other subscribes
    // over that session 0.17-0.54 s (median 0.18 s) after admitting it (two iPhones,
    // 2026-12-03: one connection per call). Started together, both would dial and hold two
    // connections, each with its own handshake, hole-punch and MTU probes, doubling what a
    // call's first second sends. So b subscribes 300 ms after a dials: b admits a's session
    // 60-150 ms after the dial on the lab's links. Not after a plays: a call's broadcast is
    // announced only to the peers the call subscribes to, so a plays only once b has
    // subscribed.
    let a_dialing = args.dir.join("a.dialing");
    if args.name == "a" {
        std::fs::write(&a_dialing, b"").unwrap();
    } else {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !a_dialing.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let subscribed =
        media::media_live_subscribe_with_addrs(call, peer_ticket.as_c_str().into(), peer_addr.as_c_str().into());
    video::media_video_set_render_cb(call, std::ptr::null(), render);
    let watching = take(video::media_video_start(call, peer_ticket.as_c_str().into()));
    assert!(
        !watching.is_empty(),
        "video watch failed: {}",
        take(video::media_video_last_error(call))
    );
    let watch_started = wall_ms();
    eprintln!("[video_pair {}] watching {other}, subscribe={subscribed}", args.name);

    if let Some(degrees) = args.rotate {
        std::thread::sleep(Duration::from_secs(args.seconds / 2));
        media::media_video_set_rotation(degrees);
        std::thread::sleep(Duration::from_secs(args.seconds - args.seconds / 2));
    } else {
        std::thread::sleep(Duration::from_secs(args.seconds));
    }
    let live = take(iroh_c_ffi::health::media_health_live_report());
    stop.store(true, Ordering::Relaxed);
    let _ = camera.join();
    let _ = audio.join();

    // Frames per 5 s window and each window's median age, from the watch start.
    let frames = FRAMES.lock().unwrap().clone();
    let windows = args.seconds.div_ceil(5) as usize;
    let mut fps = vec![0.0f64; windows];
    for &(arrived, _) in &frames {
        let w = (arrived.saturating_sub(watch_started) / 5_000) as usize;
        if w < windows {
            fps[w] += 1.0 / 5.0;
        }
    }
    // The longest wait for a picture once the video was running.
    let max_gap_ms = frames.windows(2).map(|pair| pair[1].0.saturating_sub(pair[0].0)).max();
    let record: serde_json::Value = serde_json::from_str(&live).unwrap_or(serde_json::Value::Null);
    let local = &record["report"]["local"];
    println!(
        "{}",
        serde_json::json!({
            "name": args.name, "frames": frames.len(), "fps_5s": fps, "max_gap_ms": max_gap_ms, "shapes": *SHAPES.lock().unwrap(),
            "goodput_kbps_mean": local["goodput_kbps_mean"], "delivery_bps_mean": local["delivery_bps_mean"],
            "video_frame_age_ms": local["video_frame_age_ms"], "rendition": local["video_rendition"],
            "paths": record["path_switches"],
            "goodput_kbps_2s": record["timeline"].as_array().map(|t| t.iter().step_by(4).map(|e| e["goodput_kbps"].clone()).collect::<Vec<_>>()),
            "relay_2s": record["timeline"].as_array().map(|t| t.iter().step_by(4).map(|e| e["relay"].clone()).collect::<Vec<_>>()),
            "delivery_kbps_2s": record["timeline"].as_array().map(|t| t.iter().step_by(4).map(|e| e["delivery_bps"].as_u64().map(|b| b / 1000)).collect::<Vec<_>>()),
        })
    );
    media::media_live_stop(call);
    media::media_call_close(call);
}

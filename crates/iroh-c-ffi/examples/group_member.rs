//! A headless group-call member, for `scripts/group-call-e2e.sh`.
//!
//! Drives the same FFI the apps use, with its own daemon for signaling:
//! publishes a tone, joins the room's call through `idfon room call join`,
//! follows `room call status` and keeps the mix matched to the roster
//! (`media_live_add_member` / `media_live_remove_member` on one call handle
//! from `media_call_open`), reports members whose link stayed down
//! (`media_live_take_lost_members` to `room.call.peer_lost`), and records the mix
//! from the playback callback. At the end it reports which tones it heard.
//!
//! ```text
//! group_member --idfon <cli> --socket <sock> --room <room> --hz 440 \
//!   --seconds 12 --expect 660,990 [--leave-after 6] \
//!   [--report-every 60] [--log <trace file>] [--until <unix secs>]
//! ```
//!
//! `--hz 0` publishes silence: the voice encoder pauses, as for a muted or
//! quiet member. The mix is judged in 250 ms windows as it plays (memory
//! stays flat over a long run): once a tone has been heard, each window
//! without it counts as a gap. `--report-every` prints the gaps so far as a
//! JSON line (`scripts/group-call-soak.sh` in idfon-sdk); `--log` writes the
//! FFI's tracing (redials, stalls) to a file. `--until` replaces `--seconds`
//! with a shared deadline, so members started apart end together; each
//! judges at the deadline and stays two more seconds before leaving, so no
//! one's verdict sees another leave.
//!
//! Ends with one JSON line: `{"heard": {...}, "members_max": n, "gaps": {...},
//! ...}`; exits 1 when an expected tone is missing from the last two seconds
//! of the mix (or, with `--expect-absent`, a tone that should have left is
//! still there).
//!
//! `--codec liquid`: the real LiquidCodec is the apps' (a Core ML model in
//! Swift), so a stand-in is registered. It sends each 80 ms frame as one
//! byte naming this member's tone and plays that tone back, so Liquid's own
//! path runs (its frames, its rendition, the voice pause after a 320 ms
//! hangover) with only the model faked.

use std::ffi::CString;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh_c_ffi::media;

static MIX: Mutex<Vec<f32>> = Mutex::new(Vec::new());

/// The stand-in LiquidCodec (`--codec liquid`).
mod liquid_stand_in {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// This member's tone, in Hz.
    pub static HZ: AtomicU32 = AtomicU32::new(0);
    /// One Liquid frame: 80 ms at 24 kHz.
    const FRAME: usize = 1920;

    unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
        Box::into_raw(Box::new(0f32)) as *const c_void
    }
    unsafe extern "C" fn free(handle: *const c_void) {
        drop(unsafe { Box::from_raw(handle as *mut f32) });
    }
    /// The frame becomes one byte: the tone in tens of Hz (the input's
    /// silence is judged before this, by the voice pause).
    unsafe extern "C" fn encode(_: *const c_void, _: *const f32, _: usize, out: *mut u8, cap: usize) -> i32 {
        if cap == 0 {
            return -1;
        }
        unsafe { *out = (HZ.load(Ordering::Relaxed) / 10) as u8 };
        1
    }
    /// The byte becomes 80 ms of its tone, phase-continuous per decoder.
    unsafe extern "C" fn decode(handle: *const c_void, data: *const u8, len: usize, out: *mut f32, cap: usize) -> i32 {
        if cap < FRAME {
            return -1;
        }
        let hz = if len > 0 {
            f32::from(unsafe { *data }) * 10.0
        } else {
            0.0
        };
        let phase = unsafe { &mut *(handle as *mut f32) };
        let out = unsafe { std::slice::from_raw_parts_mut(out, FRAME) };
        let step = 2.0 * std::f32::consts::PI * hz / 24_000.0;
        for sample in out.iter_mut() {
            *sample = phase.sin() * 0.25;
            *phase = (*phase + step) % (2.0 * std::f32::consts::PI);
        }
        FRAME as i32
    }
    /// A lost frame plays as silence: a gap the judge should see.
    unsafe extern "C" fn recover(_: *const c_void, _: *const u8, _: usize, _: u32, out: *mut f32, cap: usize) -> i32 {
        if cap < FRAME {
            return -1;
        }
        unsafe { std::slice::from_raw_parts_mut(out, FRAME) }.fill(0.0);
        FRAME as i32
    }

    pub fn register(hz: f32) {
        HZ.store(hz as u32, Ordering::Relaxed);
        iroh_c_ffi::liquid::media_liquid_register(std::ptr::null(), new, encode, free, new, decode, recover, free, 400);
    }
}

unsafe extern "C" fn collect(
    _: *const std::ffi::c_void,
    pcm: *const u8,
    len: usize,
    _rate: u32,
    channels: u32,
    _: u64,
) {
    let bytes = unsafe { std::slice::from_raw_parts(pcm, len) };
    let samples: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let mut mix = MIX.lock().unwrap();
    // Fold to mono for the tone check.
    let width = channels.max(1) as usize;
    mix.extend(
        samples
            .chunks_exact(width)
            .map(|f| f.iter().sum::<f32>() / width as f32),
    );
}

/// One judged slice of the mix: 250 ms at 48 kHz.
const WINDOW: usize = 12_000;
/// What the end judges: the last two seconds.
const TAIL: usize = 96_000;

/// Gaps per expected tone, judged window by window as the mix arrives.
#[derive(Default)]
struct Judge {
    /// Mix not yet judged (less than a window).
    pending: Vec<f32>,
    /// The last `TAIL` samples, for the final verdict.
    tail: Vec<f32>,
    samples: u64,
    /// Per tone: heard at least once, windows missing since, longest run, total gaps.
    armed: std::collections::BTreeMap<String, bool>,
    run: std::collections::BTreeMap<String, u64>,
    longest: std::collections::BTreeMap<String, u64>,
    gaps: std::collections::BTreeMap<String, u64>,
}

impl Judge {
    fn take(&mut self, expect: &[f32]) {
        let fresh = std::mem::take(&mut *MIX.lock().unwrap());
        self.samples += fresh.len() as u64;
        self.pending.extend(fresh);
        while self.pending.len() >= WINDOW {
            let window: Vec<f32> = self.pending.drain(..WINDOW).collect();
            for hz in expect {
                let key = format!("{hz}");
                if tone_power(&window, *hz) > 1e-4 {
                    self.armed.insert(key.clone(), true);
                    self.run.insert(key, 0);
                } else if self.armed.get(&key).copied().unwrap_or(false) {
                    *self.gaps.entry(key.clone()).or_default() += 1;
                    let run = self.run.entry(key.clone()).or_default();
                    *run += 1;
                    let run = *run;
                    let longest = self.longest.entry(key).or_default();
                    *longest = (*longest).max(run);
                }
            }
            self.tail.extend(window);
            let excess = self.tail.len().saturating_sub(TAIL);
            self.tail.drain(..excess);
        }
    }

    /// Total and longest gap per tone, in ms.
    fn report(&self) -> serde_json::Value {
        let ms = |counts: &std::collections::BTreeMap<String, u64>| -> std::collections::BTreeMap<String, u64> {
            counts
                .iter()
                .map(|(hz, n)| (hz.clone(), n * (WINDOW as u64 * 1_000 / 48_000)))
                .collect()
        };
        serde_json::json!({ "gap_ms": ms(&self.gaps), "longest_gap_ms": ms(&self.longest) })
    }
}

/// Power of `hz` in mono 48 kHz `samples` (Goertzel), normalized by length.
fn tone_power(samples: &[f32], hz: f32) -> f32 {
    let coeff = 2.0 * (2.0 * std::f32::consts::PI * hz / 48_000.0).cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2) / (samples.len().max(1) as f32).powi(2)
}

struct Args {
    idfon: String,
    socket: String,
    room: String,
    hz: f32,
    seconds: u64,
    expect: Vec<f32>,
    expect_absent: Vec<f32>,
    leave_after: Option<u64>,
    codec: String,
    /// The roster size the member must end with (members it plays).
    expect_members: Option<usize>,
    /// Seconds between progress lines (0: none).
    report_every: u64,
    /// Where the FFI's tracing goes.
    log: Option<String>,
    /// A shared deadline (Unix seconds) in place of `seconds`.
    until: Option<u64>,
}

fn args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut args = Args {
        idfon: "idfon".into(),
        socket: String::new(),
        room: String::new(),
        hz: 440.0,
        seconds: 12,
        expect: Vec::new(),
        expect_absent: Vec::new(),
        leave_after: None,
        codec: "opus".into(),
        expect_members: None,
        report_every: 0,
        log: None,
        until: None,
    };
    let list = |v: String| {
        v.split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().unwrap())
            .collect()
    };
    while let Some(flag) = it.next() {
        let value = it.next().unwrap_or_default();
        match flag.as_str() {
            "--idfon" => args.idfon = value,
            "--socket" => args.socket = value,
            "--room" => args.room = value,
            "--hz" => args.hz = value.parse().unwrap(),
            "--seconds" => args.seconds = value.parse().unwrap(),
            "--expect" => args.expect = list(value),
            "--expect-absent" => args.expect_absent = list(value),
            "--leave-after" => args.leave_after = Some(value.parse().unwrap()),
            "--codec" => args.codec = value,
            "--expect-members" => args.expect_members = Some(value.parse().unwrap()),
            "--report-every" => args.report_every = value.parse().unwrap(),
            "--log" => args.log = Some(value),
            "--until" => args.until = Some(value.parse().unwrap()),
            other => panic!("unknown flag {other}"),
        }
    }
    args
}

fn cli(args: &Args, rest: &[&str]) -> serde_json::Value {
    let out = Command::new(&args.idfon)
        .args(["--socket", &args.socket])
        .args(rest)
        .arg("--json")
        .output()
        .expect("run idfon");
    serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null)
}

fn take_string(ptr: safer_ffi::prelude::char_p::Box) -> String {
    ptr.to_str().to_string()
}

fn main() {
    let args = args();
    if let Some(log) = &args.log {
        iroh_c_ffi::util::init_tracing(log.into());
    }
    media::media_audio_set_playback_cb(std::ptr::null(), collect);
    if args.codec == "liquid" {
        liquid_stand_in::register(args.hz);
    }
    // The room call's media handle: every per-call entry below takes it.
    let call_id = CString::new(format!("group-{}", args.room)).unwrap();
    let media_call = media::media_call_open(call_id.as_c_str().into());

    // Publish a tone through the push source, as the apps push their mic.
    let source = CString::new("push").unwrap();
    let codec = CString::new(args.codec.clone()).unwrap();
    let ticket = take_string(media::media_live_start_with_profile(
        media_call,
        1,
        0,
        source.as_c_str().into(),
        codec.as_c_str().into(),
        24_000,
        1,
    ));
    assert!(
        !ticket.is_empty(),
        "publish failed: {}",
        take_string(media::media_live_last_error(media_call))
    );
    let stop = Arc::new(AtomicBool::new(false));
    let pusher = {
        let stop = stop.clone();
        let hz = args.hz;
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut n = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let frame: Vec<f32> = (0..480)
                    .map(|i| (2.0 * std::f32::consts::PI * hz * (n + i) as f32 / 24_000.0).sin() * 0.25)
                    .collect();
                unsafe { media::media_audio_push_frames(frame.as_ptr(), 480, 1) };
                n += 480;
                // Real time: 20 ms per push, against the start, not the last push.
                let due = started + Duration::from_micros(n as u64 * 1_000_000 / 24_000);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
    };
    let addr = take_string(media::media_live_endpoint_addr(media_call));
    let joined = cli(
        &args,
        &[
            "room",
            "call",
            "join",
            &args.room,
            "--ticket",
            &ticket,
            "--addr",
            &addr,
            "--audio-codec",
            &args.codec,
        ],
    );
    eprintln!(
        "[group_member {}] joined: {}",
        args.hz, joined["result"]["call"]["people"]
    );

    // Follow the roster: add new members, drop ones that left.
    let mut playing: std::collections::BTreeMap<String, String> = Default::default();
    let mut members_max = 0usize;
    let started = Instant::now();
    let deadline = match args.until {
        Some(until) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            started + Duration::from_secs(until.saturating_sub(now))
        }
        None => started + Duration::from_secs(args.seconds),
    };
    let mut left = false;
    let mut rejoins = 0usize;
    let mut lost_reported = 0usize;
    let mut judge = Judge::default();
    let mut last_report = Instant::now();
    while Instant::now() < deadline {
        judge.take(&args.expect);
        if args.report_every > 0 && last_report.elapsed() >= Duration::from_secs(args.report_every) {
            last_report = Instant::now();
            let mut line = judge.report();
            line["t"] = started.elapsed().as_secs().into();
            line["members"] = playing.len().into();
            println!("{line}");
        }
        if let Some(after) = args.leave_after {
            if !left && started.elapsed() >= Duration::from_secs(after) {
                cli(&args, &["room", "call", "leave", &args.room]);
                media::media_call_close(media_call);
                stop.store(true, Ordering::Relaxed);
                left = true;
                eprintln!("[group_member {}] left", args.hz);
            }
        }
        if !left {
            // Members whose link stayed down: tell the daemon, as the apps do.
            let lost: Vec<String> =
                serde_json::from_str(&take_string(media::media_live_take_lost_members(media_call))).unwrap_or_default();
            for ticket in lost {
                let Some(peer) = playing.iter().find(|(_, t)| **t == ticket).map(|(p, _)| p.clone()) else {
                    continue;
                };
                eprintln!("[group_member {}] member lost {}", args.hz, &peer[..8]);
                lost_reported += 1;
                let params = serde_json::json!({"room": args.room, "peer": peer}).to_string();
                cli(&args, &["rpc", "room.call.peer_lost", &params]);
            }
            let status = cli(&args, &["room", "call", "status", &args.room]);
            // The daemon forgot us (it restarted) while we still want in: re-join
            // with the same broadcast, as the apps do.
            let call = &status["result"]["call"];
            let daemon_up = status["ok"].as_bool() == Some(true);
            if daemon_up && call["joined"].as_bool() != Some(true) && call["refused"].is_null() {
                eprintln!(
                    "[group_member {}] daemon no longer has us in the call; re-joining",
                    args.hz
                );
                rejoins += 1;
                cli(
                    &args,
                    &[
                        "room",
                        "call",
                        "join",
                        &args.room,
                        "--ticket",
                        &ticket,
                        "--addr",
                        &addr,
                        "--audio-codec",
                        &args.codec,
                    ],
                );
            }
            let roster: std::collections::BTreeMap<String, (String, String)> = status["result"]["call"]["members"]
                .as_array()
                .map(|members| {
                    members
                        .iter()
                        .filter_map(|m| {
                            Some((
                                m["peer"].as_str()?.to_string(),
                                (
                                    m["ticket"].as_str()?.to_string(),
                                    m["addr"].as_str().unwrap_or("").to_string(),
                                ),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            members_max = members_max.max(roster.len());
            for (peer, ticket) in playing.clone() {
                if roster.get(&peer).map(|(t, _)| t) != Some(&ticket) {
                    let t = CString::new(ticket).unwrap();
                    media::media_live_remove_member(media_call, t.as_c_str().into());
                    playing.remove(&peer);
                    eprintln!("[group_member {}] member left {}", args.hz, &peer[..8]);
                }
            }
            for (peer, (ticket, addr)) in &roster {
                if playing.contains_key(peer) {
                    continue;
                }
                let t = CString::new(ticket.clone()).unwrap();
                let a = CString::new(addr.clone()).unwrap();
                let result = media::media_live_add_member(media_call, t.as_c_str().into(), a.as_c_str().into());
                eprintln!(
                    "[group_member {}] member joined {} result={result}",
                    args.hz,
                    &peer[..8]
                );
                if result == 0 || result == 2 {
                    playing.insert(peer.clone(), ticket.clone());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    // Judge the last two seconds of the mix.
    judge.take(&args.expect);
    let tail = &judge.tail;
    let heard = |hz: f32| tone_power(tail, hz) > 1e-4;
    let mut report = serde_json::Map::new();
    for hz in args.expect.iter().chain(&args.expect_absent) {
        report.insert(format!("{hz}"), serde_json::json!(heard(*hz)));
    }
    let members_final = playing.len();
    let ok = args.expect.iter().all(|hz| heard(*hz))
        && args.expect_absent.iter().all(|hz| !heard(*hz))
        && args.expect_members.is_none_or(|n| n == members_final);
    let mut line = serde_json::json!({
        "hz": args.hz, "heard": report, "members_max": members_max, "members_final": members_final, "rejoins": rejoins,
        "lost_reported": lost_reported,
        "mix_samples": judge.samples, "left": left, "ok": ok,
    });
    if let serde_json::Value::Object(gaps) = judge.report() {
        line.as_object_mut().unwrap().extend(gaps);
    }
    println!("{line}");
    if args.until.is_some() {
        // The others judge at the same deadline: stay until they have.
        std::thread::sleep(Duration::from_secs(2));
    }
    if !left {
        cli(&args, &["room", "call", "leave", &args.room]);
        media::media_call_close(media_call);
        stop.store(true, Ordering::Relaxed);
    }
    let _ = pusher.join();
    std::process::exit(if ok { 0 } else { 1 });
}

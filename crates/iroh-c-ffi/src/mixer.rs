//! Group-call mixer (docs/group-live-chat.md, G0).
//!
//! Each listen leg paces its member's audio through its own jitter buffer
//! (`seam::PacedPlayback`) and pushes the result here instead of to the shell.
//! One thread sums the members every 10 ms and hands the shell a single
//! stream, so the shell's playback callback keeps seeing one producer, however
//! many members talk. It is stereo while any member's audio is.
//!
//! With one member there is nothing to mix: its audio passes straight to the
//! shell on the leg's own pacing thread, so a 1:1 call pays none of the mix's
//! prebuffer (two 20 ms chunks plus up to a 10 ms tick). The mix takes over
//! when a second member joins, and hands back when one is left. Until then
//! the mixer's thread sleeps: it used to tick through every 1:1 call, 100
//! wakeups a second for nothing.
//!
//! The device fallback needs none of this: moq's playback `Engine` already
//! mixes every sink opened on it, so legs share one engine instead.
//!
//! Every call's legs feed the one mixer (the shell has one playback bus). A
//! member of a call on hold stays in the mixer but is not audible: it is left
//! out of the mix and of the one-member pass-through, so the focused call's
//! lone leg still passes straight through.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Output rate. Every leg decodes to 48 kHz f32.
pub(crate) const RATE: u32 = 48_000;
const TICK: Duration = Duration::from_millis(10);
const TICK_FRAMES: usize = (RATE as usize) / 100;
/// A member starts contributing once it holds this much, or two of its
/// chunks, whichever is more, so a leg that emits 20 ms chunks every 20 ms
/// does not alternate between data and silence on a 10 ms tick.
const MIN_PREBUFFER_FRAMES: usize = TICK_FRAMES;
/// Past this a member's queue drops its oldest audio: the leg's clock runs
/// ahead of the mixer's, and latency must not grow without bound.
const MAX_QUEUE_FRAMES: usize = (RATE as usize) / 10;

/// Where the mix goes: interleaved f32 at [`RATE`] with `channels` channels.
pub(crate) type Sink = Box<dyn Fn(&[f32], u32) + Send + Sync>;

struct Member {
    /// The call the leg belongs to, for per-call levels.
    group: u64,
    /// Who this is (the leg's broadcast ticket), for levels.
    label: String,
    /// Whether the member is heard: its call's focus. A member that is not
    /// is dropped from the mix, its pushes discarded.
    audible: Arc<AtomicBool>,
    /// The channels its audio arrives with (1 or 2).
    channels: u32,
    queue: VecDeque<f32>,
    started: bool,
    largest_chunk: usize,
    /// Smoothed RMS of the member's recent audio, for speaking indicators:
    /// rises at once, decays about 20% per 20 ms chunk.
    level: f32,
}

struct Inner {
    // carried-state: scope=leg, ends=MemberInput::drop removes the member when its leg ends
    members: Mutex<HashMap<u64, Member>>,
    /// Signaled, under `members`, when there may be something to mix, and at
    /// the stop.
    wake: Condvar,
    /// Output channels (1 or 2): the most any member has now, so a member who
    /// turns stereo on mid-call is heard in stereo. Fixed by the first member
    /// until 2026-12-22, which folded such a member to mono for the rest of
    /// the call. Written under `members`, which holds queues of this width.
    channels: AtomicU32,
    stop: AtomicBool,
    next_id: AtomicU64,
    sink: Sink,
    /// Ticks the thread ran.
    #[cfg(test)]
    ticks: AtomicU64,
}

/// The running mixer. Dropping it stops the thread.
pub(crate) struct Mixer {
    inner: Arc<Inner>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// One member's input. Dropping it removes the member from the mix.
pub(crate) struct MemberInput {
    id: u64,
    inner: Arc<Inner>,
}

impl Mixer {
    pub(crate) fn start(sink: Sink) -> Self {
        let inner = Arc::new(Inner {
            members: Mutex::new(HashMap::new()),
            wake: Condvar::new(),
            channels: AtomicU32::new(1),
            stop: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            sink,
            #[cfg(test)]
            ticks: AtomicU64::new(0),
        });
        let thread_inner = inner.clone();
        let thread = std::thread::Builder::new()
            .name("idfon-mixer".into())
            .spawn(move || run(thread_inner))
            .expect("spawn mixer thread");
        Self {
            inner,
            thread: Some(thread),
        }
    }

    /// Add a member of call `group`, named `label`, whose audio arrives with
    /// `channels` channels and is heard while `audible` is set.
    pub(crate) fn add(
        &self,
        group: u64,
        label: impl Into<String>,
        channels: u32,
        audible: Arc<AtomicBool>,
    ) -> MemberInput {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut members = self.inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
        members.insert(
            id,
            Member {
                group,
                label: label.into(),
                audible,
                channels: channels.clamp(1, 2),
                queue: VecDeque::new(),
                started: false,
                largest_chunk: 0,
                level: 0.0,
            },
        );
        self.inner.fit_channels(&mut members);
        drop(members);
        MemberInput {
            id,
            inner: self.inner.clone(),
        }
    }

    /// The current level (smoothed RMS, 0..1) of each member of call `group`, by label.
    pub(crate) fn levels(&self, group: u64) -> Vec<(String, f32)> {
        let members = self.inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut levels: Vec<(String, f32)> = members
            .values()
            .filter(|member| member.group == group)
            .map(|member| (member.label.clone(), member.level))
            .collect();
        levels.sort_by(|a, b| a.0.cmp(&b.0));
        levels
    }

    pub(crate) fn member_count(&self) -> usize {
        self.inner
            .members
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        {
            // Under the lock, so the thread is either waiting or yet to look.
            let _members = self.inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
            self.inner.stop.store(true, Ordering::Relaxed);
        }
        self.inner.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Inner {
    /// Make the output as wide as the widest member. What is queued has the old
    /// width, so a change starts every member's prebuffer over.
    fn fit_channels(&self, members: &mut HashMap<u64, Member>) {
        let Some(widest) = members.values().map(|member| member.channels).max() else {
            return;
        };
        if self.channels.swap(widest, Ordering::Relaxed) != widest {
            for member in members.values_mut() {
                member.queue.clear();
                member.started = false;
            }
        }
    }
}

impl Member {
    fn audible(&self) -> bool {
        self.audible.load(Ordering::Relaxed)
    }
}

/// The loudest sample a member adds. Over full scale on purpose: a decoder
/// overshoots a little on loud music, and that must reach the limiter as it is.
const MAX_SAMPLE: f32 = 2.0;

/// `pcm` with samples no speaker can play taken out: 0 for one that is not a
/// number or infinite, [`MAX_SAMPLE`] for one far over full scale.
///
/// WARNING: Regression Zone. Every sample a peer sends passes here before
/// anything adds it up (Security invariant in AGENTS.md). A catalog may name
/// "pcm", whose floats arrive as the peer wrote them: until 2026-12-23 one NaN
/// or 1e30 in a group call set the limiter's gain to NaN or nothing, and every
/// other member went silent, for good or while it lasted. Check:
/// `a_members_bad_samples_do_not_silence_the_others`.
fn playable(pcm: &[f32]) -> std::borrow::Cow<'_, [f32]> {
    // Also false for a NaN.
    if pcm.iter().all(|sample| sample.abs() <= MAX_SAMPLE) {
        return pcm.into();
    }
    pcm.iter()
        .map(|sample| {
            if sample.is_finite() {
                sample.clamp(-MAX_SAMPLE, MAX_SAMPLE)
            } else {
                0.0
            }
        })
        .collect()
}

impl MemberInput {
    /// Queue interleaved f32 `pcm` with `channels` channels, converting to the
    /// mix's channel count. Discarded while the member is not audible.
    pub(crate) fn push(&self, pcm: &[f32], channels: u32) {
        let pcm = &*playable(pcm);
        let mut members = self.inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
        let out = self.inner.channels.load(Ordering::Relaxed);
        let heard = members.values().filter(|member| member.audible()).count();
        let Some(member) = members.get_mut(&self.id) else {
            return;
        };
        if !member.audible() {
            // On hold: nothing to hear, nothing to show. Its prebuffer starts
            // over when it is heard again.
            member.level = 0.0;
            member.queue.clear();
            member.started = false;
            return;
        }
        let solo = heard == 1;
        let channels = channels.max(1) as usize;
        let out = out as usize;
        member.level = smoothed_level(member.level, pcm, channels);
        if solo {
            // Pass through: drop anything queued while others were in the mix.
            member.queue.clear();
            member.started = false;
            drop(members);
            if channels == out {
                (self.inner.sink)(pcm, out as u32);
            } else {
                let mut converted = Vec::with_capacity(pcm.len() / channels * out);
                for frame in pcm.chunks_exact(channels) {
                    match (channels, out) {
                        (1, 2) => converted.extend([frame[0], frame[0]]),
                        (_, 1) => converted.push(frame.iter().sum::<f32>() / channels as f32),
                        _ => converted.extend_from_slice(&frame[..2]),
                    }
                }
                (self.inner.sink)(&converted, out as u32);
            }
            return;
        }
        let frames = pcm.len() / channels;
        member.largest_chunk = member.largest_chunk.max(frames);
        for frame in pcm.chunks_exact(channels) {
            match (channels, out) {
                (a, b) if a == b => member.queue.extend(frame.iter().copied()),
                (1, 2) => {
                    member.queue.push_back(frame[0]);
                    member.queue.push_back(frame[0]);
                }
                // Down to mono: average the channels.
                (_, 1) => member.queue.push_back(frame.iter().sum::<f32>() / channels as f32),
                // More than stereo in: keep the first two.
                _ => member.queue.extend(frame[..2].iter().copied()),
            }
        }
        let max = MAX_QUEUE_FRAMES * out;
        if member.queue.len() > max {
            let excess = member.queue.len() - max;
            member.queue.drain(..excess);
        }
        // Two or more are heard: only here does the mix have work, whether a
        // member joined or a held one came back.
        drop(members);
        self.inner.wake.notify_one();
    }
}

impl std::fmt::Debug for MemberInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberInput")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for MemberInput {
    fn drop(&mut self) {
        let mut members = self.inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
        members.remove(&self.id);
        self.inner.fit_channels(&mut members);
    }
}

/// The mix's ceiling: a limiter holds peaks under it.
const CEILING: f32 = 0.9;
/// How fast the limiter's gain recovers after a loud stretch, per 10 ms tick
/// (about 0.5 s to recover most of the way).
const RELEASE: f32 = 0.05;

fn run(inner: Arc<Inner>) {
    let mut next = Instant::now() + TICK;
    let mut mix: Vec<f32> = Vec::new();
    // Limiter gain: drops at once when several loud members would clip, and
    // recovers slowly, so the mix stays clean instead of distorting.
    let mut gain = 1.0f32;
    loop {
        {
            let mut members = inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
            let mut waited = false;
            // One audible member passes through on its own thread (see `push`).
            while !inner.stop.load(Ordering::Relaxed) && members.values().filter(|member| member.audible()).count() < 2
            {
                members = inner.wake.wait(members).unwrap_or_else(|poison| poison.into_inner());
                waited = true;
            }
            if waited {
                next = Instant::now() + TICK;
            }
        }
        if inner.stop.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(test)]
        inner.ticks.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        next += TICK;
        // A long stall (debugger, suspended app): do not burst to catch up.
        if Instant::now() > next + TICK * 5 {
            next = Instant::now() + TICK;
        }
        let mut any = false;
        let channels;
        {
            let mut members = inner.members.lock().unwrap_or_else(|poison| poison.into_inner());
            channels = inner.channels.load(Ordering::Relaxed);
            let width = channels as usize;
            mix.clear();
            mix.resize(TICK_FRAMES * width, 0.0);
            // One left since the tick began: it passes through now.
            if members.values().filter(|member| member.audible()).count() < 2 {
                continue;
            }
            for member in members.values_mut().filter(|member| member.audible()) {
                if !member.started {
                    let prebuffer = MIN_PREBUFFER_FRAMES.max(member.largest_chunk * 2) * width;
                    if member.queue.len() < prebuffer {
                        continue;
                    }
                    member.started = true;
                }
                if member.queue.is_empty() {
                    // Ran dry: rebuild the prebuffer before contributing again.
                    member.started = false;
                    continue;
                }
                any = true;
                let take = member.queue.len().min(mix.len());
                for (slot, sample) in mix.iter_mut().zip(member.queue.drain(..take)) {
                    *slot += sample;
                }
            }
        }
        if any {
            let peak = mix.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            let target = if peak > CEILING { CEILING / peak } else { 1.0 };
            gain = if target < gain {
                target
            } else {
                gain + (target - gain) * RELEASE
            };
            for sample in mix.iter_mut() {
                *sample *= gain;
                // Backstop: a residual overshoot must not wrap.
                if sample.abs() > CEILING {
                    *sample = sample.signum() * (CEILING + (sample.abs() - CEILING).tanh() * (1.0 - CEILING));
                }
            }
        }
        (inner.sink)(&mix, channels);
    }
}

/// A speaking indicator's level after `pcm` (interleaved, `channels` wide):
/// its RMS at once when louder, else the level before fading by a fifth every
/// 960 frames (20 ms at 48 kHz).
pub(crate) fn smoothed_level(before: f32, pcm: &[f32], channels: usize) -> f32 {
    if pcm.is_empty() {
        return before;
    }
    let rms = (pcm.iter().map(|x| x * x).sum::<f32>() / pcm.len() as f32).sqrt();
    let chunks = (pcm.len() / channels.max(1)) as f32 / 960.0;
    rms.max(before * 0.8f32.powf(chunks))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An audible member of call 1.
    fn add(mixer: &Mixer, label: impl Into<String>, channels: u32) -> MemberInput {
        mixer.add(1, label, channels, Arc::new(AtomicBool::new(true)))
    }

    fn collect() -> (Sink, Arc<Mutex<Vec<f32>>>) {
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink_out = out.clone();
        (
            Box::new(move |pcm: &[f32], _channels: u32| sink_out.lock().unwrap().extend_from_slice(pcm)),
            out,
        )
    }

    #[test]
    fn a_members_bad_samples_do_not_silence_the_others() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let bad = add(&mixer, "bad", 1);
        let bad_chunk: Vec<f32> = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 0.0]
            .into_iter()
            .cycle()
            .take(960)
            .collect();
        // Alone it passes straight through.
        bad.push(&bad_chunk, 1);
        let heard = std::mem::take(&mut *out.lock().unwrap());
        assert_eq!(heard.len(), 960);
        assert!(heard.iter().all(|x| x.abs() <= MAX_SAMPLE), "solo");

        let good = add(&mixer, "good", 1);
        for _ in 0..5 {
            bad.push(&bad_chunk, 1);
            good.push(&[0.5; 960], 1);
        }
        std::thread::sleep(Duration::from_millis(60));
        drop(bad);
        std::thread::sleep(TICK * 3);
        let heard = std::mem::take(&mut *out.lock().unwrap());
        assert!(heard.iter().all(|x| x.is_finite()), "a bad sample reached the mix");
        // Where the bad member had a zero, the good one is heard.
        let loudest = heard.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!((0.1..=1.0).contains(&loudest), "{loudest}");
        let levels = mixer.levels(1);
        assert!(levels.iter().all(|(_, level)| level.is_finite()), "{levels:?}");
        // Still heard after it: the gain is no NaN and recovers.
        let other = add(&mixer, "other", 1);
        out.lock().unwrap().clear();
        for _ in 0..40 {
            good.push(&[0.25; 960], 1);
            other.push(&[0.25; 960], 1);
            std::thread::sleep(Duration::from_millis(20));
        }
        let peak = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((peak - 0.5).abs() < 0.05, "{peak}");
    }

    /// A little over full scale is a decoder's overshoot: passed on as it is.
    #[test]
    fn an_overshoot_passes_unchanged() {
        assert!(matches!(playable(&[1.1, -1.2, 0.0]), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn two_members_sum_and_a_removed_member_leaves_the_mix() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let a = add(&mixer, "m", 1);
        let b = add(&mixer, "m", 1);
        // 100 ms (the queue cap) of constant 0.25 from each, in 20 ms chunks.
        for _ in 0..5 {
            a.push(&[0.25; 960], 1);
            b.push(&[0.25; 960], 1);
        }
        std::thread::sleep(Duration::from_millis(50));
        let peak = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((peak - 0.5).abs() < 1e-3, "summed level {peak}");
        drop(b);
        assert_eq!(mixer.member_count(), 1);
        // A mix tick computed before the drop may still reach the sink; let it
        // land before clearing.
        std::thread::sleep(TICK * 3);
        // Alone again: its audio passes straight through.
        out.lock().unwrap().clear();
        a.push(&[0.25; 960], 1);
        let after = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((after - 0.25).abs() < 1e-3, "one member left, level {after}");
    }

    /// A mono and a stereo member heard together: the mix is stereo, the mono one in the middle.
    #[test]
    fn mono_and_stereo_members_mix_in_stereo() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let mono = add(&mixer, "m", 1);
        let stereo = add(&mixer, "s", 2);
        let frame: Vec<f32> = [0.2f32, 0.4].repeat(960);
        for _ in 0..5 {
            mono.push(&[0.1; 960], 1);
            stereo.push(&frame, 2);
        }
        std::thread::sleep(Duration::from_millis(60));
        let heard = out.lock().unwrap();
        let (left, right) = heard.as_chunks::<2>().0.iter().fold((0.0f32, 0.0f32), |peak, side| {
            (peak.0.max(side[0]), peak.1.max(side[1]))
        });
        assert!(
            (left - 0.3).abs() < 1e-3 && (right - 0.5).abs() < 1e-3,
            "left {left}, right {right}"
        );
    }

    #[test]
    fn a_lone_member_passes_straight_through() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let a = add(&mixer, "m", 1);
        a.push(&[0.25; 960], 1);
        // Delivered at once, on the pushing thread: no prebuffer, no tick.
        assert_eq!(out.lock().unwrap().len(), 960);
        assert!(mixer.inner.members.lock().unwrap()[&a.id].queue.is_empty());
    }

    /// Nothing to mix, nothing to wake for: a 1:1 call, or a second member on
    /// hold. The mix starts again as soon as two are heard.
    #[test]
    fn the_mixer_sleeps_until_two_members_are_heard() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let ticks = || mixer.inner.ticks.load(Ordering::Relaxed);
        let a = add(&mixer, "a", 1);
        let heard = Arc::new(AtomicBool::new(false));
        let b = mixer.add(2, "b", 1, heard.clone());
        for _ in 0..3 {
            a.push(&[0.25; 960], 1);
            b.push(&[0.25; 960], 1);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ticks(), 0, "one member is heard");
        heard.store(true, Ordering::Relaxed);
        out.lock().unwrap().clear();
        for _ in 0..5 {
            a.push(&[0.25; 960], 1);
            b.push(&[0.25; 960], 1);
        }
        std::thread::sleep(Duration::from_millis(50));
        let peak = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((peak - 0.5).abs() < 1e-3, "both are heard: {peak}");
        drop(b);
        std::thread::sleep(TICK * 3);
        let settled = ticks();
        std::thread::sleep(TICK * 5);
        assert_eq!(ticks(), settled, "one member again");
    }

    #[test]
    fn levels_follow_each_member_and_decay() {
        let (sink, _out) = collect();
        let mixer = Mixer::start(sink);
        let loud = add(&mixer, "loud", 1);
        let quiet = add(&mixer, "quiet", 1);
        loud.push(&[0.5; 960], 1);
        quiet.push(&[0.05; 960], 1);
        let levels = mixer.levels(1);
        assert_eq!(levels[0].0, "loud");
        assert!(
            (levels[0].1 - 0.5).abs() < 1e-3 && (levels[1].1 - 0.05).abs() < 1e-3,
            "{levels:?}"
        );
        for _ in 0..10 {
            loud.push(&[0.0; 960], 1);
        }
        let after = mixer.levels(1)[0].1;
        assert!(after < 0.06, "decays in silence: {after}");
    }

    #[test]
    fn loud_members_are_limited_not_clipped() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let members: Vec<MemberInput> = (0..6).map(|i| add(&mixer, format!("m{i}"), 1)).collect();
        for _ in 0..5 {
            for member in &members {
                member.push(&[0.5; 960], 1);
            }
        }
        std::thread::sleep(Duration::from_millis(60));
        let out = out.lock().unwrap();
        let peak = out.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(peak <= CEILING + 1e-4, "held under the ceiling: {peak}");
        assert!(peak > 0.8, "limited, not silenced: {peak}");
    }

    #[test]
    fn a_member_queue_is_capped() {
        let (sink, _out) = collect();
        let mixer = Mixer::start(sink);
        let a = add(&mixer, "m", 1);
        let _b = add(&mixer, "m", 1);
        for _ in 0..100 {
            a.push(&[0.1; 960], 1);
        }
        let len = mixer.inner.members.lock().unwrap()[&a.id].queue.len();
        assert!(len <= MAX_QUEUE_FRAMES, "queue {len}");
    }

    /// Hold: a member of a held call is out of the mix and shows no level,
    /// and the focused call's lone member passes straight through again.
    #[test]
    fn a_held_member_is_silent_and_the_focused_one_passes_through() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let focused = Arc::new(AtomicBool::new(true));
        let held_focus = Arc::new(AtomicBool::new(true));
        let a = mixer.add(1, "a", 1, focused.clone());
        let held = mixer.add(2, "b", 1, held_focus.clone());
        held.push(&[0.5; 960], 1);
        assert!(mixer.levels(2)[0].1 > 0.4, "heard while focused");
        held_focus.store(false, Ordering::Relaxed);
        held.push(&[0.5; 960], 1);
        assert_eq!(mixer.levels(2), vec![("b".to_string(), 0.0)], "no level on hold");
        assert_eq!(mixer.levels(1).len(), 1, "levels are per call");
        // Two members, one audible: it passes through at once, on its own thread.
        std::thread::sleep(TICK * 3);
        out.lock().unwrap().clear();
        a.push(&[0.25; 960], 1);
        assert_eq!(out.lock().unwrap().len(), 960, "passed straight through");
        let peak = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((peak - 0.25).abs() < 1e-3, "only the focused call: {peak}");
        // Back from hold: both are mixed.
        held_focus.store(true, Ordering::Relaxed);
        for _ in 0..5 {
            a.push(&[0.25; 960], 1);
            held.push(&[0.25; 960], 1);
        }
        std::thread::sleep(Duration::from_millis(50));
        let peak = out.lock().unwrap().iter().cloned().fold(0.0f32, f32::max);
        assert!((peak - 0.5).abs() < 1e-3, "both mixed again: {peak}");
        assert_eq!(mixer.member_count(), 2, "the held member never left");
    }

    /// The output is as wide as the widest member now, not the first one: a member who turns stereo on mid-call
    /// was folded to mono for the rest of it (2026-12-22). Mono again when they turn it off or leave.
    #[test]
    fn the_output_follows_the_widest_member() {
        let widths = Arc::new(Mutex::new(Vec::new()));
        let seen = widths.clone();
        let mixer = Mixer::start(Box::new(move |pcm: &[f32], channels: u32| {
            seen.lock().unwrap().push((channels, pcm.to_vec()));
        }));
        let last = || widths.lock().unwrap().last().cloned().expect("heard");
        let voice = add(&mixer, "voice", 1);
        voice.push(&[0.1; 4], 1);
        assert_eq!(last(), (1, vec![0.1; 4]));
        drop(voice);
        let music = add(&mixer, "music", 2);
        music.push(&[0.1, 0.5], 2);
        assert_eq!(last(), (2, vec![0.1, 0.5]), "left and right stay apart");
        // A mono member beside them hears nothing change; both come out in stereo.
        let voice = add(&mixer, "voice", 1);
        assert_eq!(mixer.inner.channels.load(Ordering::Relaxed), 2);
        drop(music);
        voice.push(&[0.2; 2], 1);
        assert_eq!(last(), (1, vec![0.2; 2]), "mono again");
    }

    /// Any samples, of any width (crates/idfon-stress): what plays is a number
    /// a speaker takes.
    #[test]
    fn any_samples_play_as_numbers() {
        let (sink, out) = collect();
        let mixer = Mixer::start(sink);
        let member = add(&mixer, "bad", 2);
        idfon_stress::rounds("member samples", |rng| {
            let pcm: Vec<f32> = (0..rng.below(64)).map(|_| f32::from_bits(rng.bits() as u32)).collect();
            member.push(&pcm, rng.below(9) as u32);
            let heard = std::mem::take(&mut *out.lock().unwrap());
            assert!(heard.iter().all(|x| x.abs() <= MAX_SAMPLE), "{heard:?}");
        });
        assert!(mixer.levels(1).iter().all(|(_, level)| level.is_finite()));
    }
}

//! Seeded, repeatable stress input for the parsers that take bytes or text
//! from another device. See the README.
//!
//! Every case has its own seed, made from the run's seed, the test's name and
//! the case's number, so a failure is run again by itself with
//! `IDFON_STRESS_SEED` and `IDFON_STRESS_CASE`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Cases a test runs in the normal suite, unless [`BRIEF`] ends it first.
const CASES: u64 = 1_500;
/// How long a test runs in the normal suite.
const BRIEF: Duration = Duration::from_millis(250);
/// A case slower than this fails. A parser takes a megabyte in a fraction of
/// it, debug build and busy machine included; one whose time grows with the
/// square of its input takes many times as long.
const SLOW: Duration = Duration::from_secs(4);
/// A case that has not ended by now never will: the run stops and says which.
const HUNG: Duration = Duration::from_secs(60);
/// The largest input made: a wire frame's limit.
pub const LARGEST: usize = 1024 * 1024;
/// One allocation may be this many times the input ...
const ALLOCATION_FACTOR: usize = 256;
/// ... and this much for the smallest of them.
const ALLOCATION_FLOOR: usize = 64 * 1024 * 1024;

/// A small seeded generator (SplitMix64).
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn bits(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Below `n`; 0 when `n` is.
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.bits() % n as u64) as usize
    }

    /// True once in `n`.
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }

    /// A number a parser is likely to get wrong: a boundary, one beside it, or
    /// any at all.
    pub fn number(&mut self) -> u64 {
        const EDGES: [u64; 16] = [
            0,
            1,
            2,
            0x7f,
            0xff,
            0x7fff,
            0xffff,
            0x7fff_ffff,
            0xffff_ffff,
            1 << 32,
            1 << 53,
            1 << 62,
            i64::MAX as u64,
            1 << 63,
            u64::MAX - 1,
            u64::MAX,
        ];
        match self.below(4) {
            0 => self.bits(),
            1 => self.bits() >> self.below(64),
            2 => EDGES[self.below(EDGES.len())]
                .wrapping_add(self.bits() % 3)
                .wrapping_sub(1),
            _ => EDGES[self.below(EDGES.len())],
        }
    }

    /// Mostly short, sometimes long, now and then as long as a frame.
    fn length(&mut self) -> usize {
        match self.below(400) {
            0 => self.below(LARGEST),
            1..=20 => self.below(20_000),
            _ => self.below(80),
        }
    }
}

/// Runs `check` on `samples` as they are, then on changed copies of them.
#[track_caller]
pub fn bytes(name: &str, samples: &[&[u8]], check: impl Fn(&[u8])) {
    run(
        name,
        samples.len(),
        |rng, case| {
            let mut input = match case {
                Case::Sample(at) => samples[at].to_vec(),
                Case::Changed => rng.pick(samples).to_vec(),
            };
            if matches!(case, Case::Changed) {
                for _ in 0..=rng.below(5) {
                    change_bytes(rng, &mut input, samples);
                }
            }
            input
        },
        |input: &Vec<u8>, _| check(input),
        |input| input.len(),
    );
}

/// As [`bytes`], for a parser of text: every case is valid UTF-8, and the
/// changes know JSON's numbers, strings and nesting.
#[track_caller]
pub fn text(name: &str, samples: &[&str], check: impl Fn(&str)) {
    run(
        name,
        samples.len(),
        |rng, case| {
            let mut input = match case {
                Case::Sample(at) => samples[at].to_owned(),
                Case::Changed => rng.pick(samples).to_owned(),
            };
            if matches!(case, Case::Changed) {
                for _ in 0..=rng.below(5) {
                    change_text(rng, &mut input, samples);
                }
            }
            input
        },
        |input: &String, _| check(input),
        |input| input.len(),
    );
}

/// Runs `check` with a fresh generator each time, for what takes numbers or a
/// series of steps rather than one input.
#[track_caller]
pub fn rounds(name: &str, check: impl Fn(&mut Rng)) {
    run(
        name,
        0,
        |rng, _| rng.bits(),
        |seed, _| check(&mut Rng::new(*seed)),
        |_| 0,
    );
}

/// How long `IDFON_STRESS_SECS` gives each parser; none in the normal suite,
/// where a test leaves out what takes over a second.
pub fn long() -> Option<Duration> {
    env("IDFON_STRESS_SECS").map(Duration::from_secs)
}

/// A megabyte of each of `parts` repeated must take no longer than any other
/// case: a parser that goes back over what it has read shows here.
#[track_caller]
pub fn large(name: &str, parts: &[&str], check: impl Fn(&str)) {
    let watch = Watch::start(name);
    for part in parts.iter().filter(|part| !part.is_empty()) {
        let input = part.repeat(LARGEST / part.len());
        measured(name, &watch, 0, 0, &input, input.len(), || check(&input));
    }
}

/// `text` with one to six changes, for a test that builds its own input.
pub fn changed(rng: &mut Rng, text: &str) -> String {
    let mut input = text.to_owned();
    for _ in 0..=rng.below(5) {
        change_text(rng, &mut input, &[text]);
    }
    input
}

#[derive(Clone, Copy)]
enum Case {
    Sample(usize),
    Changed,
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

#[track_caller]
fn run<I: std::fmt::Debug>(
    name: &str,
    samples: usize,
    make: impl Fn(&mut Rng, Case) -> I,
    check: impl Fn(&I, u64),
    size: impl Fn(&I) -> usize,
) {
    let seed = env("IDFON_STRESS_SEED").unwrap_or(1);
    let only = env("IDFON_STRESS_CASE");
    let long = long();
    let named = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let watch = Watch::start(name);
    let started = Instant::now();
    let mut case = only.unwrap_or(0);
    loop {
        let mut rng =
            Rng::new(named ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ case.wrapping_mul(0xd6e8_feb8_6659_fd93));
        let kind = match usize::try_from(case) {
            Ok(at) if at < samples => Case::Sample(at),
            _ => Case::Changed,
        };
        let input = make(&mut rng, kind);
        measured(name, &watch, seed, case, &input, size(&input), || check(&input, case));
        case += 1;
        let over = match long {
            Some(long) => started.elapsed() >= long,
            None => case >= CASES || (started.elapsed() >= BRIEF && case >= samples as u64),
        };
        if over || only.is_some() {
            break;
        }
    }
    if long.is_some() {
        eprintln!(
            "stress {name}: {case} cases in {:.1} s",
            started.elapsed().as_secs_f64()
        );
    }
}

/// Runs one case, and fails it for its time or for one allocation far past its
/// input's size. A panic in it says which case it was.
#[track_caller]
fn measured<I: std::fmt::Debug>(
    name: &str,
    watch: &Watch,
    seed: u64,
    case: u64,
    input: &I,
    size: usize,
    check: impl FnOnce(),
) {
    let label = || {
        format!(
            "stress {name}: IDFON_STRESS_SEED={seed} IDFON_STRESS_CASE={case}, {size} bytes: {}",
            shown(input)
        )
    };
    let told = Told(&label);
    watch.begin(format!("{name}, seed {seed}, case {case}, {size} bytes"));
    LARGEST_ALLOCATION.set(0);
    let started = Instant::now();
    check();
    let took = started.elapsed();
    let largest = LARGEST_ALLOCATION.get();
    watch.end();
    assert!(took < SLOW, "took {took:?}");
    let allowed = (size * ALLOCATION_FACTOR).max(ALLOCATION_FLOOR);
    assert!(largest <= allowed, "allocated {largest} bytes at once");
    drop(told);
}

/// Prints the case when its check panics.
struct Told<'a>(&'a dyn Fn() -> String);

impl Drop for Told<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", (self.0)());
        }
    }
}

/// An input as Rust would write it, its start only when it is long.
fn shown(input: &impl std::fmt::Debug) -> String {
    let mut text = format!("{input:?}");
    if text.len() > 2_000 {
        let end = (0..=2_000).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
        text.truncate(end);
        text.push_str(" ...");
    }
    text
}

/// Ends the process when a case never returns: nothing else can stop it, and a
/// test that hangs says nothing.
struct Watch {
    state: Arc<(Mutex<Watched>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Watched {
    running: Option<(Instant, String)>,
    done: bool,
}

impl Watch {
    fn start(name: &str) -> Self {
        let state = Arc::new((Mutex::new(Watched::default()), Condvar::new()));
        let watched = state.clone();
        let name = name.to_owned();
        let thread = std::thread::spawn(move || {
            let (state, wake) = &*watched;
            let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());
            while !state.done {
                if let Some((since, case)) = &state.running {
                    if since.elapsed() > HUNG {
                        eprintln!("stress {name}: never ended: {case}");
                        std::process::abort();
                    }
                }
                state = wake
                    .wait_timeout(state, Duration::from_secs(1))
                    .unwrap_or_else(|poison| poison.into_inner())
                    .0;
            }
        });
        Self {
            state,
            thread: Some(thread),
        }
    }

    fn set(&self, running: Option<(Instant, String)>) {
        self.state.0.lock().unwrap_or_else(|poison| poison.into_inner()).running = running;
    }

    fn begin(&self, case: String) {
        self.set(Some((Instant::now(), case)));
    }

    fn end(&self) {
        self.set(None);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.state.0.lock().unwrap_or_else(|poison| poison.into_inner()).done = true;
        self.state.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// carried-state: scope=test, ends=set to 0 as each case starts
thread_local! {
    // carried-state: scope=test, ends=set to 0 as each case starts
    static LARGEST_ALLOCATION: Cell<usize> = const { Cell::new(0) };
}

/// The system's allocator, noting the largest single allocation on each
/// thread: a buffer sized by a number in the input shows here. A test binary
/// sets it (`#[global_allocator]`); without it sizes go unchecked.
pub struct Meter;

impl Meter {
    fn note(size: usize) {
        // The thread may be ending, its locals gone.
        let _ = LARGEST_ALLOCATION.try_with(|largest| largest.set(largest.get().max(size)));
    }
}

// SAFETY: every call goes to `System` unchanged; noting a size allocates nothing.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::note(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        Self::note(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

/// A range of `len`, usually short.
fn range(rng: &mut Rng, len: usize) -> std::ops::Range<usize> {
    let start = rng.below(len + 1);
    let most = if rng.one_in(4) {
        len - start
    } else {
        (len - start).min(16)
    };
    start..start + rng.below(most + 1)
}

fn change_bytes(rng: &mut Rng, input: &mut Vec<u8>, samples: &[&[u8]]) {
    match rng.below(9) {
        0 if !input.is_empty() => {
            let at = rng.below(input.len());
            input[at] ^= 1 << rng.below(8);
        }
        1 if !input.is_empty() => {
            let at = rng.below(input.len());
            input[at] = rng.bits() as u8;
        }
        2 => input.truncate(rng.below(input.len() + 1)),
        3 => {
            let cut = range(rng, input.len());
            input.drain(cut);
        }
        4 => {
            let part = range(rng, input.len());
            repeat(rng, input, part);
        }
        5 => {
            let other = rng.pick(samples);
            let part = range(rng, other.len());
            let at = rng.below(input.len() + 1);
            input.splice(at..at, other[part].iter().copied());
        }
        6 => {
            let at = rng.below(input.len() + 1);
            let more: Vec<u8> = (0..rng.length()).map(|_| rng.bits() as u8).collect();
            input.splice(at..at, more);
        }
        // A number of 1, 2, 4 or 8 bytes, either way round.
        _ => {
            let width = 1 << rng.below(4);
            if input.len() < width {
                return;
            }
            let at = rng.below(input.len() - width + 1);
            let number = rng.number();
            let bytes = if rng.one_in(2) {
                number.to_le_bytes()[..width].to_vec()
            } else {
                number.to_be_bytes()[8 - width..].to_vec()
            };
            input[at..at + width].copy_from_slice(&bytes);
        }
    }
    input.truncate(LARGEST);
}

/// `part` of `input` over again, up to [`LARGEST`].
fn repeat(rng: &mut Rng, input: &mut Vec<u8>, part: std::ops::Range<usize>) {
    if part.is_empty() {
        return;
    }
    let most = (LARGEST.saturating_sub(input.len()) / part.len()).max(1);
    let times = rng.length().min(most);
    let copy = input[part.clone()].repeat(times);
    input.splice(part.end..part.end, copy);
}

/// Text that parsers trip on: line ends and separators of every kind,
/// invisible and combining characters, and quoting.
const ODD: &[&str] = &[
    "\0",
    "\r",
    "\n",
    "\r\n",
    "\n\n",
    "\t",
    " ",
    "\u{85}",
    "\u{a0}",
    "\u{2028}",
    "\u{202e}",
    "\u{feff}",
    "\u{301}",
    "\u{fffd}",
    "👩‍👩‍👧‍👦",
    "é",
    "漢",
    "\"",
    "\\",
    "\\\"",
    "\\u0000",
    "\\ud800",
    "%",
    "%2",
    "%00",
    "%2e%2e%2f",
    "../",
    "/",
    ":",
    ";",
    ",",
    "=",
    "==",
    "&",
    "#",
    "?",
    "@",
    "{",
    "}",
    "[",
    "]",
    "null",
    "true",
    "{}",
    "[]",
    "\"\"",
    "IDFON-",
];

/// Numbers as text, up to ones no type holds.
const NUMBERS: &[&str] = &[
    "0",
    "-0",
    "-1",
    "1",
    "00",
    "1.5",
    "0.04",
    "-1.5",
    "4294967295",
    "4294967296",
    "9007199254740993",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "18446744073709551615",
    "18446744073709551616",
    "1e19",
    "1e300",
    "1e-300",
    "1e999",
    "NaN",
    "inf",
    "+1",
];

fn boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn text_range(rng: &mut Rng, text: &str) -> std::ops::Range<usize> {
    let part = range(rng, text.len());
    boundary(text, part.start)..boundary(text, part.end)
}

fn change_text(rng: &mut Rng, input: &mut String, samples: &[&str]) {
    let at = rng.below(input.len() + 1);
    let at = boundary(input, at);
    match rng.below(12) {
        0 => input.truncate(at),
        1 => {
            let part = text_range(rng, input);
            input.replace_range(part, "");
        }
        2 => {
            let part = text_range(rng, input);
            let mut bytes = std::mem::take(input).into_bytes();
            repeat(rng, &mut bytes, part);
            *input = String::from_utf8(bytes).expect("whole characters repeated");
        }
        3 => {
            let other = rng.pick(samples);
            let part = text_range(rng, other);
            input.insert_str(at, &other[part]);
        }
        4 | 5 => input.insert_str(at, rng.pick(ODD)),
        6 => {
            let odd = rng.pick(ODD);
            let times = rng.length().min(LARGEST / odd.len());
            input.insert_str(at, &odd.repeat(times));
        }
        // Another number in a number's place, or put in anywhere.
        7 | 8 => {
            let number = match rng.below(3) {
                0 => rng.number().to_string(),
                _ => rng.pick(NUMBERS).to_owned(),
            };
            let start = input[at..].find(|c: char| c.is_ascii_digit()).map(|found| at + found);
            let Some(start) = start else {
                input.insert_str(at, &number);
                return;
            };
            let end = input[start..]
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .map_or(input.len(), |found| start + found);
            input.replace_range(start..end, &number);
        }
        // Another value in the place of a quoted string.
        9 | 10 => {
            let Some(start) = input[at..].find('"').map(|found| at + found) else {
                return;
            };
            let Some(end) = input[start + 1..].find('"').map(|found| start + 1 + found + 1) else {
                return;
            };
            let value = match rng.below(6) {
                0 => rng.pick(NUMBERS).to_owned(),
                1 => format!("\"{}\"", "a".repeat(rng.length())),
                2 => format!("\"{}\"", rng.pick(ODD).replace(['"', '\\'], "x")),
                3 => "null".to_owned(),
                4 => "\"\"".to_owned(),
                _ => nested(rng),
            };
            input.replace_range(start..end, &value);
        }
        _ => {
            let nested = nested(rng);
            input.insert_str(at, &nested);
        }
    }
    if input.len() > LARGEST {
        input.truncate(boundary(input, LARGEST));
    }
}

/// JSON inside JSON: within a parser's limit, at it, or far past it.
fn nested(rng: &mut Rng) -> String {
    let depth = match rng.below(4) {
        0 => rng.below(8),
        1 | 2 => 100 + rng.below(40),
        _ => rng.length(),
    };
    let depth = depth.min(LARGEST / 8);
    if rng.one_in(2) {
        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
    } else {
        format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[global_allocator]
    static METER: Meter = Meter;

    fn failure(run: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let panic = std::panic::catch_unwind(run).expect_err("fails");
        match panic.downcast::<String>() {
            Ok(text) => *text,
            Err(panic) => panic
                .downcast::<&str>()
                .map(|text| text.to_string())
                .unwrap_or_default(),
        }
    }

    #[test]
    fn the_same_cases_come_every_time() {
        let seen = || {
            let inputs = Mutex::new(Vec::new());
            text("again", &["{\"a\":[1,\"b\"]}"], |input| {
                let mut inputs = inputs.lock().unwrap();
                if inputs.len() < 200 {
                    inputs.push(input.to_owned());
                }
            });
            inputs.into_inner().unwrap()
        };
        let first = seen();
        assert_eq!(first[0], "{\"a\":[1,\"b\"]}", "samples come unchanged first");
        assert_eq!(first, seen());
    }

    #[test]
    fn a_buffer_sized_by_the_input_fails_the_case() {
        let error = failure(|| {
            large("allocation", &["1"], |_| {
                drop(std::hint::black_box(Vec::<u8>::with_capacity(1 << 30)))
            });
        });
        assert!(error.contains("allocated 1073741824 bytes at once"), "{error}");
    }

    #[test]
    fn a_panic_ends_the_run() {
        let error = failure(|| bytes("panic", &[b"abcdef"], |input| assert!(input.len() > 3, "short")));
        assert_eq!(error, "short");
    }
}

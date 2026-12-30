//! One headless 1:1 video call (`crates/iroh-c-ffi/examples/video_pair.rs`,
//! sides `a` and `b`) across a patchbay lab, with our own `iroh-relay` inside
//! the lab. Linux only; run as root in the patchbay VM (`../video-call.sh`).
//!
//! ```text
//! pb-video-call --pair <video_pair> --relay <iroh-relay> --out <dir>
//!     --cond <name> [--relay-only] [--switch-at SECS] [--seconds N]
//!     [--buffer-ms MS] [--jitter-ms MS] [--loss-pct PCT] [--nat] [--tls]
//!     [--content FILE] [--audio opus|liquid] [--relay-cap BYTES_PER_SEC[:BURST]]
//!     [--extra-addrs N] [--dual-stack] [--fade-seed N] [--wander-seed N] [--ping]
//!     [--no-camera] [--camera-off FROM:TO] [--still EVERY:LASTS] [--gaps EVERY:MS] [--outage EVERY:MS]
//!     [--grant MIN:MAX]
//!     [--start RUNG:BPS]
//!     [--cell CARRIER/SCENARIO [--cell-start MS] [--cell-dir DIR]]
//! ```
//!
//! `--start RUNG:BPS` gives both sides a start kept from an earlier call
//! (video_pair `--start`; e.g. `low:125000`: their video settled on the low
//! rung and ours at 125 kbps), as an app keeps one per contact and network;
//! without it each side's call is its first.
//!
//! `--grant MIN:MAX` makes `a`'s uplink wait for airtime as a phone's
//! cellular uplink does: a packet that finds the link idle waits MIN-MAX ms
//! (uniform) for the next send slot, and every packet that queued meanwhile
//! goes out in that slot. A phone with nothing buffered must ask the cell
//! for a grant before it sends: 18-24 ms on LTE with a 5 ms request period
//! (arXiv 2211.08298), about 5-11 ms on measured 5G (GBR-CC, SIGCOMM '26).
//! It is netem's `slot` on the WAN egress of `a`'s router, with no delay of
//! its own (a netem delay on the same qdisc would hide part of the wait), so
//! it adds to the condition on `a`'s own egress. A frame that rides a slot
//! audio already opened waits less, as on a real uplink. No HARQ resends or
//! proactive grants; `b`'s uplink stays as the condition makes it.
//!
//! `--camera-off FROM:TO` turns `a`'s camera off from FROM to TO seconds into
//! its run (FROM 0: it starts off), as a phone's camera goes off while its
//! user is in another app; `b`'s stays on.
//!
//! `--still EVERY:LASTS` holds `a`'s picture still LASTS seconds of every
//! EVERY (the same frame again, as a phone set down or a camera flip): its
//! encoder sends little, and the video rate's sent cap reads it.
//!
//! `--gaps EVERY:MS` stops `a`'s frames for MS milliseconds every EVERY
//! seconds, as a phone's camera flip rebuilds its capture session.
//!
//! `--outage EVERY:MS` loses every packet both ways for MS milliseconds, EVERY
//! seconds after the last time, longer than a fade, as a phone's dead spot does;
//! when is in `outages-<side>.out`. It needs `--loss-pct 0`, and doesn't mix with
//! what else changes the link: `-fades`, `-wander`, `--switch-at`, `--cell`.
//!
//! Topology: routers `net-a`, `net-b` (public IPv4, or home NAT with `--nat`)
//! and `dc` with the relay. The condition goes on the egress of both `a` and
//! `b`, with half the round trip each way, so each direction of the call has
//! exactly one bottleneck (the sender's own uplink) with the condition's rate,
//! loss and buffer, and the round trip is the condition's. With
//! `--relay-only` both sides run `IDFON_RELAY_ONLY=1`: the media crosses the
//! same shaped uplinks plus the relay's TCP hop.
//!
//! With `--tls` the relay serves HTTPS and QUIC address discovery, with a
//! throwaway lab CA the endpoints trust through `IDFON_RELAY_CA_FILE`; that
//! is how a NATed endpoint learns its public address, so `--nat` implies it
//! (without it the two NATed sides never punch through and stay relayed).
//!
//! `--extra-addrs N` gives `a` and `b` N more IPv4 addresses each, on a dummy
//! interface, that nothing routes to. A phone offers 12-13 addresses (Wi-Fi,
//! cellular, IPv6) where a lab side has one; iroh offers these to the peer, whose
//! hole-punch probes to them cross its shaped uplink and die past it. On 500 kbps
//! they delay call start (docs/media-adaptation.md item 15).
//!
//! `--dual-stack` gives every router, and so `a` and `b`, IPv6 as well as
//! IPv4, so each side has two addresses the other reaches, as two phones on
//! one home network do, and iroh can open a direct path on each.
//!
//! `<cond>-wander` holds each side's uplink delay at `<cond>`'s plus an extra
//! that stands whatever is sent: 16-26 ms held 0.3-1.5 s at a time, and one
//! step in ten a dip to none for 100-200 ms ([`WANDER_LOOP`];
//! `wander-<side>.out`: `wander <wall ms> <extra ms>`). It models what a
//! phone's cellular uplink read in two real calls (2026-12-11, 2026-12-12):
//! 10-30 ms on 95% of its ticks, at any rate (the cell gives 40-85% of
//! readings at 10 ms or more, 2026-12-12). netem's `rate` keeps packets in order when the delay falls (a packet
//! never leaves before the one ahead of it); at 1 Gbit it adds no delay of
//! its own. `--wander-seed N` gives two builds the same wander.
//!
//! `--cell tmobile/driving` puts `a` on a recorded cellular link: its call
//! runs inside CellReplay's `mm-cellular` shell (NSDI '25, GPL-3.0, built
//! in the VM by `video-call.sh cell-setup`, never part of this repo), which
//! replays that phone's uplink and downlink as recorded under a light load
//! and a saturating one: the delay a call's packets see, the grant bursts,
//! and the capacity beyond them. Traces (5G, `/opt/cellreplay`): `tmobile/`
//! `driving`, `stationary-good`, `weak-signal`; `verizon/` `walking`,
//! `stationary-good`, `crowded`. `--cell-start MS` starts the replay that far
//! into the trace (two builds on one start meet the same link). `--cond`
//! still shapes both sides' lab uplinks (use `wifi --jitter-ms 0 --loss-pct 0`,
//! so the trace is the only impairment), and both run at a 1392
//! byte MTU, the shell's: it refuses larger packets.
//!
//! `--switch-at` models a Wi-Fi to LTE handover on `a`: `a` starts on a home
//! NAT router with the `wifi` condition, and at that second its interface is
//! replugged onto a carrier-NAT router and the condition becomes `lte`
//! (`--jitter-ms` applies to it too).
//!
//! Writes to `--out`: `a.log`/`b.log` (stderr, with the `per-call record`,
//! `video rung`/`video rate` lines and the scratch samples), `a.out`/`b.out`
//! (the result JSON), `relay.log`, `queue-a.out`/`queue-b.out` (each uplink's
//! qdisc stats and relay TCP Send-Q every 50 ms: the real bottleneck queue),
//! `events.jsonl` and
//! `meta.json`. No endpoint ids or keys; the lab addresses appear only in the
//! raw logs.

use std::fs::File;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use patchbay::{Device, IpSupport, Lab, LinkCondition, LinkDirection, RouterPreset};

const RELAY_PORT: u16 = 3340;
/// The relay's HTTPS port with `--tls` (QUIC address discovery is on 7842).
const RELAY_TLS_PORT: u16 = 3443;
/// Where `--download` fetches from, on the relay's host.
const DOWNLOAD_PORT: u16 = 3480;

struct Args {
    pair: PathBuf,
    relay: PathBuf,
    out: PathBuf,
    cond: String,
    relay_only: bool,
    switch_at: Option<u64>,
    seconds: u64,
    buffer_ms: Option<u32>,
    jitter_ms: Option<u32>,
    /// Overrides the condition's netem loss (`--loss-pct 0`: none).
    loss_pct: Option<f32>,
    nat: bool,
    /// The relay serves HTTPS and QUIC address discovery (implied by `--nat`).
    tls: bool,
    /// Raw 720x1280 BGRA footage for the camera (video_pair `--content`).
    content: Option<PathBuf>,
    /// `opus` or `liquid` (video_pair `--audio`).
    audio: Option<String>,
    /// The relay's per-client cap: bytes per second, and the burst in bytes
    /// (iroh-relay's default when unset).
    relay_cap: Option<(u32, Option<u32>)>,
    /// Unroutable addresses added to each side (`--extra-addrs`).
    extra_addrs: u8,
    /// Every router, and so `a` and `b`, has IPv4 and IPv6.
    dual_stack: bool,
    /// Seeds a `-fades` condition's fades, so two builds can meet the same ones.
    fade_seed: Option<u16>,
    /// Seeds a `-wander` condition's wander, so two builds can meet the same one.
    wander_seed: Option<u16>,
    /// Each side pings the other every 20 ms through the lab (`ping-<side>.out`).
    ping: bool,
    /// Both cameras stay off: an audio-only call.
    no_camera: bool,
    /// `a`'s camera is off from the first to the second second of its run.
    camera_off: Option<String>,
    /// `--still EVERY:LASTS`: `a`'s picture still LASTS seconds of every EVERY.
    still: Option<String>,
    /// `--gaps EVERY:MS`: `a`'s frames stop MS milliseconds every EVERY seconds.
    gaps: Option<String>,
    /// `--outage EVERY:MS`: both sides lose every packet for MS milliseconds,
    /// EVERY seconds after the last time.
    outage: Option<(u64, u64)>,
    /// `a`'s uplink waits this many ms (min, max) for a send slot when idle.
    grant: Option<(u32, u32)>,
    /// `b`'s downlink: Mbit/s, and the ms of packets its queue holds.
    downlink: Option<(u32, u32)>,
    /// `b` downloads over TCP, as fast as it goes, from the first to the second second.
    download: Option<(u64, u64)>,
    /// Both sides' kept start, as video_pair `--start` JSON.
    start: Option<String>,
    /// Both sides on one router, as two phones on one home network.
    same_lan: bool,
    /// Routable IPv6 addresses added to each side's LAN interface, as a phone's
    /// temporary addresses (needs `--dual-stack`).
    v6_addrs: u8,
    /// A recorded cellular link for `a` (`<carrier>/<scenario>` under `cell_dir`).
    cell: Option<String>,
    /// How far into the cellular trace the replay starts, in ms.
    cell_start: u64,
    cell_dir: PathBuf,
}

fn args() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mut args = Args {
        pair: PathBuf::new(),
        relay: PathBuf::new(),
        out: PathBuf::new(),
        cond: String::new(),
        relay_only: false,
        switch_at: None,
        seconds: 50,
        buffer_ms: None,
        jitter_ms: None,
        loss_pct: None,
        nat: false,
        tls: false,
        content: None,
        audio: None,
        cell: None,
        cell_start: 0,
        cell_dir: PathBuf::from("/opt/cellreplay"),
        relay_cap: None,
        extra_addrs: 0,
        dual_stack: false,
        fade_seed: None,
        wander_seed: None,
        ping: false,
        no_camera: false,
        camera_off: None,
        still: None,
        gaps: None,
        outage: None,
        grant: None,
        downlink: None,
        download: None,
        start: None,
        same_lan: false,
        v6_addrs: 0,
    };
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--relay-only" => args.relay_only = true,
            "--nat" => args.nat = true,
            "--tls" => args.tls = true,
            "--dual-stack" => args.dual_stack = true,
            "--ping" => args.ping = true,
            "--no-camera" => args.no_camera = true,
            "--same-lan" => args.same_lan = true,
            _ => {
                let value = it.next().with_context(|| format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--pair" => args.pair = value.into(),
                    "--relay" => args.relay = value.into(),
                    "--out" => args.out = value.into(),
                    "--cond" => args.cond = value,
                    "--switch-at" => args.switch_at = Some(value.parse()?),
                    "--seconds" => args.seconds = value.parse()?,
                    "--buffer-ms" => args.buffer_ms = Some(value.parse()?),
                    "--jitter-ms" => args.jitter_ms = Some(value.parse()?),
                    "--loss-pct" => args.loss_pct = Some(value.parse()?),
                    "--content" => args.content = Some(value.into()),
                    "--audio" => args.audio = Some(value),
                    "--extra-addrs" => args.extra_addrs = value.parse()?,
                    "--v6-addrs" => args.v6_addrs = value.parse()?,
                    "--fade-seed" => args.fade_seed = Some(value.parse()?),
                    "--wander-seed" => args.wander_seed = Some(value.parse()?),
                    "--cell" => args.cell = Some(value),
                    "--cell-start" => args.cell_start = value.parse()?,
                    "--cell-dir" => args.cell_dir = value.into(),
                    "--camera-off" => {
                        let (from, to) = value.split_once(':').context("--camera-off FROM:TO")?;
                        anyhow::ensure!(
                            from.parse::<u64>()? < to.parse::<u64>()?,
                            "--camera-off FROM:TO needs FROM before TO"
                        );
                        args.camera_off = Some(value);
                    }
                    "--still" => {
                        let (every, lasts) = value.split_once(':').context("--still EVERY:LASTS")?;
                        anyhow::ensure!(
                            lasts.parse::<u64>()? < every.parse::<u64>()?,
                            "--still EVERY:LASTS needs LASTS under EVERY"
                        );
                        args.still = Some(value);
                    }
                    "--gaps" => {
                        let (every, ms) = value.split_once(':').context("--gaps EVERY:MS")?;
                        anyhow::ensure!(
                            ms.parse::<u64>()? < every.parse::<u64>()? * 1_000,
                            "--gaps EVERY:MS needs MS under EVERY seconds"
                        );
                        args.gaps = Some(value);
                    }
                    "--outage" => {
                        let (every, ms) = value.split_once(':').context("--outage EVERY:MS")?;
                        let (every, ms): (u64, u64) = (every.parse()?, ms.parse()?);
                        anyhow::ensure!(
                            0 < ms && ms < every * 1_000,
                            "--outage EVERY:MS needs MS under EVERY seconds"
                        );
                        args.outage = Some((every, ms));
                    }
                    "--start" => {
                        let (rung, bps) = value.split_once(':').context("--start RUNG:BPS")?;
                        let bps: u64 = bps.parse().context("--start RUNG:BPS")?;
                        args.start = Some(serde_json::json!({ "rung": rung, "bps": bps }).to_string());
                    }
                    "--grant" => {
                        let (min, max) = value.split_once(':').context("--grant MIN:MAX")?;
                        let (min, max): (u32, u32) = (min.parse()?, max.parse()?);
                        anyhow::ensure!(0 < max && min <= max, "--grant MIN:MAX needs 0 < MAX and MIN <= MAX");
                        args.grant = Some((min, max));
                    }
                    "--downlink" => {
                        let (mbit, ms) = value.split_once(':').context("--downlink MBIT:BUFFER_MS")?;
                        let (mbit, ms): (u32, u32) = (mbit.parse()?, ms.parse()?);
                        anyhow::ensure!(mbit > 0 && ms > 0, "--downlink MBIT:BUFFER_MS needs both over 0");
                        args.downlink = Some((mbit, ms));
                    }
                    "--download" => {
                        let (from, to) = value.split_once(':').context("--download FROM:TO")?;
                        let (from, to): (u64, u64) = (from.parse()?, to.parse()?);
                        anyhow::ensure!(from < to, "--download FROM:TO needs FROM before TO");
                        args.download = Some((from, to));
                    }
                    "--relay-cap" => {
                        let (rate, burst) = match value.split_once(':') {
                            Some((rate, burst)) => (rate.parse()?, Some(burst.parse()?)),
                            None => (value.parse()?, None),
                        };
                        args.relay_cap = Some((rate, burst));
                    }
                    other => bail!("unknown flag {other}"),
                }
            }
        }
    }
    args.tls |= args.nat;
    if args.pair.as_os_str().is_empty() || args.relay.as_os_str().is_empty() || args.out.as_os_str().is_empty() {
        bail!("--pair, --relay and --out are required");
    }
    if args.cond.is_empty() {
        args.cond = if args.switch_at.is_some() {
            "wifi".into()
        } else {
            bail!("--cond is required")
        };
    }
    // The shell's own addresses are 100.64.0.1/2, inside the carrier NAT's
    // 100.64.0.0/10, and a replug would leave its MTU unset.
    if args.cell.is_some() && (args.nat || args.switch_at.is_some()) {
        bail!("--cell takes neither --nat nor --switch-at");
    }
    // The slot sits on `a`'s router's WAN side: a replug moves `a` off it, a
    // shared router carries `b`'s packets too, and a cell call has its own.
    if args.grant.is_some() && (args.cell.is_some() || args.switch_at.is_some() || args.same_lan) {
        bail!("--grant takes none of --cell, --switch-at, --same-lan");
    }
    // The queue sits on `b`'s own router, which a shared one is not.
    if args.downlink.is_some() && (args.cell.is_some() || args.same_lan) {
        bail!("--downlink takes neither --cell nor --same-lan");
    }
    Ok(args)
}

/// The link conditions, by name. The degrade rungs are copied from iroh's
/// `tests/patchbay/degrade.rs`; `rtt_ms` also sizes the tbf buffer to one
/// round trip unless `--buffer-ms` overrides it.
fn condition(name: &str) -> Result<LinkCondition> {
    Ok(match name {
        // Half of where a 1:1 call starts (450 kbps of video plus audio): a
        // start that guessed too high.
        "cap250-rtt60" => LinkCondition::new().rate_kbit(250).rtt_ms(60).label("cap250-rtt60"),
        "cap500-rtt40" => LinkCondition::new().rate_kbit(500).rtt_ms(40).label("cap500-rtt40"),
        "cap1200-rtt60" => LinkCondition::new().rate_kbit(1200).rtt_ms(60).label("cap1200-rtt60"),
        // A home LAN whose round trip, like the 13-20 ms of a 2026-12-11 call between
        // two phones on one Wi-Fi, is over the 10 ms past which iroh holepunches again
        // every 60 s.
        "lan-rtt16" => LinkCondition::new().rate_mbit(100).rtt_ms(16).label("lan-rtt16"),
        "weak-4g" => LinkCondition::new()
            .rate_mbit(8)
            .rtt_ms(90)
            .jitter_ms(15)
            .loss_pct(2.0)
            .loss_burst_pkts(8)
            .label("weak-4g"),
        "slow-3g" => LinkCondition::new()
            .rate_mbit(3)
            .rtt_ms(200)
            .jitter_ms(30)
            .loss_pct(3.0)
            .loss_burst_pkts(10)
            .label("slow-3g"),
        "congested-cellular" => LinkCondition::new()
            .rate_kbit(1500)
            .rtt_ms(300)
            .jitter_ms(40)
            .loss_pct(5.0)
            .loss_burst_pkts(12)
            .label("congested-cellular"),
        // patchbay presets: 200 Mbit, 8 ms, 15 ms buffer / 40 Mbit, 50 ms,
        // 100 ms buffer.
        "wifi" => LinkCondition::wifi(),
        "lte" => LinkCondition::mobile_4g(),
        // `<name>-fades`: the rate, delay and buffer of `<name>`, no netem loss
        // or jitter, and fades instead ([`FADE_LOOP`]): all of a side's
        // packets lost for a few hundred ms at a time, as when Wi-Fi or a
        // radio link fades out. On a real LAN call (2026-12-04) Wi-Fi fades
        // cut the video rate 39% each. netem's burst loss models no fade: its
        // bursts are counted in packets, and a QUIC sender that hears nothing
        // sends a probe or two per probe timeout, each timeout twice the
        // last. On `wifi` with bursts of 50 packets, a burst held a side's
        // audio back 3-38 s and stopped the video for the rest of most calls
        // (2026-12-04, with either loss rule); with shorter bursts, a
        // side that sends fewer packets waits longer for each burst to end.
        // `<name>-wander`: the rate, delay and buffer of `<name>`, no netem
        // loss or jitter, and an uplink delay that wanders ([`WANDER_LOOP`]).
        other => match other.strip_suffix("-fades").or_else(|| other.strip_suffix("-wander")) {
            Some(base) => condition(base)?
                .jitter_ms(0)
                .loss_pct(0.0)
                .label(Box::leak(other.to_string().into_boxed_str())),
            _ => bail!("unknown condition {other}"),
        },
    })
}

fn wall_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn event(out: &Path, name: &str, extra: serde_json::Value) {
    use std::io::Write as _;
    let mut line = serde_json::json!({ "wall_ms": wall_ms(), "event": name });
    if let (Some(line), Some(extra)) = (line.as_object_mut(), extra.as_object()) {
        line.extend(extra.clone());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out.join("events.jsonl"))
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn describe(cond: &LinkCondition) -> serde_json::Value {
    serde_json::json!({
        "label": cond.label,
        "rate_kbit": cond.rate_kbit,
        "one_way_ms": cond.latency_ms,
        "jitter_ms": cond.jitter_ms,
        "loss_pct": cond.loss_pct,
        "loss_burst_pkts": cond.loss_burst_pkts,
        "buffer_ms": cond.buffer_ms,
    })
}

fn main() -> Result<()> {
    let args = args()?;
    // mm-cellular runs as the invoking user and gains root through its setuid
    // bit, which needs both ids mapped. patchbay's user namespace maps only
    // the runner's own id (root, under sudo), so a cell call stays in the
    // initial namespace; the runner already runs as root there.
    if args.cell.is_none() {
        patchbay::init_userns()?;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(args))
}

async fn run(args: Args) -> Result<()> {
    let out = std::fs::canonicalize(&args.out).or_else(|_| {
        std::fs::create_dir_all(&args.out)?;
        std::fs::canonicalize(&args.out)
    })?;
    let mut cond = condition(&args.cond)?;
    if let Some(ms) = args.buffer_ms {
        cond = cond.buffer_ms(ms);
    }
    // netem applies jitter per packet from its time-sorted queue, so any
    // jitter reorders packets (QUIC then declares some of them lost);
    // `--jitter-ms 0` is the control.
    if let Some(ms) = args.jitter_ms {
        cond = cond.jitter_ms(ms);
    }
    if let Some(pct) = args.loss_pct {
        cond = cond.loss_pct(pct);
    }
    // `--jitter-ms` holds after the handover too: the `lte` preset's netem jitter
    // reordered packets, QUIC called 12-28% of them lost, and the rate sank to its floor.
    let after = args
        .switch_at
        .map(|_| {
            condition("lte").map(|lte| match args.jitter_ms {
                Some(ms) => lte.jitter_ms(ms),
                None => lte,
            })
        })
        .transpose()?;

    // A cell call runs outside patchbay's user namespace (see main), where
    // patchbay's mounts could reach the VM itself; the lab VM is throwaway.
    let lab = if args.cell.is_some() {
        Lab::builder().allow_real_root().build().await?
    } else {
        Lab::new().await?
    };
    let ip = if args.dual_stack {
        IpSupport::DualStack
    } else {
        IpSupport::V4Only
    };
    let router = |name: &'static str, preset: RouterPreset| {
        let lab = &lab;
        async move { lab.add_router(name).preset(preset).ip_support(ip).build().await }
    };
    let dc = router("dc", RouterPreset::PublicV4).await?;
    let home = if args.nat {
        RouterPreset::Home
    } else {
        RouterPreset::PublicV4
    };
    let (net_a, lte) = if args.switch_at.is_some() {
        (
            router("wifi", RouterPreset::Home).await?,
            Some(router("lte", RouterPreset::IspCgnat).await?),
        )
    } else {
        (router("net-a", home).await?, None)
    };
    let net_b = if args.same_lan {
        anyhow::ensure!(lte.is_none(), "--same-lan and --switch-at do not mix");
        None
    } else {
        Some(router("net-b", home).await?)
    };
    let relay = lab.add_device("relay").iface("eth0", dc.id()).build().await?;
    let a = lab.add_device("a").iface("eth0", net_a.id()).build().await?;
    let b_net = net_b.as_ref().map_or(net_a.id(), |net| net.id());
    let b = lab.add_device("b").iface("eth0", b_net).build().await?;
    for dev in [&a, &b] {
        dev.iface("eth0")
            .context("eth0")?
            .set_condition(cond, LinkDirection::Egress)
            .await?;
    }
    if let Some((min, max)) = args.grant {
        let wan = net_a.interfaces().into_iter().next().context("net-a has no WAN")?;
        let script = format!(
            "set -e; tc qdisc replace dev {wan} root netem slot {min}ms {max}ms limit 10000; tc qdisc show dev {wan}",
            wan = wan.name()
        );
        let mut cmd = tokio::process::Command::new("/bin/bash");
        cmd.args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(out.join("grant-a.out"))?))
            .stderr(Stdio::from(File::create(out.join("grant-a.log"))?));
        let status = net_a.spawn_command(cmd).context("spawn grant")?.wait().await?;
        anyhow::ensure!(status.success(), "the grant slot on net-a failed: {status}");
    }
    if let Some((mbit, ms)) = args.downlink {
        let net_b = net_b.as_ref().context("--downlink needs b on its own router")?;
        let b_ip = b.ip().context("b has no IPv4")?;
        // One queue for everything `b` receives, as a home router's: the call and a download wait in it together.
        let script = format!(
            "set -e; dev=$(ip -o route get {b_ip} | sed -n 's/.* dev \\([^ ]*\\).*/\\1/p'); \
             tc qdisc replace dev $dev root tbf rate {mbit}mbit burst 32kb latency {ms}ms; tc qdisc show dev $dev"
        );
        let mut cmd = tokio::process::Command::new("/bin/bash");
        cmd.args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(out.join("downlink-b.out"))?))
            .stderr(Stdio::from(File::create(out.join("downlink-b.log"))?));
        let status = net_b.spawn_command(cmd).context("spawn downlink")?.wait().await?;
        anyhow::ensure!(status.success(), "shaping b's downlink failed: {status}");
    }
    if args.v6_addrs > 0 {
        anyhow::ensure!(args.dual_stack, "--v6-addrs needs --dual-stack");
        for (side, dev) in [(1, &a), (2, &b)] {
            // More hosts in the interface's own /64, so they route like the first.
            let script = format!(
                "set -e; net=$(ip -6 -o addr show dev eth0 scope global | awk '{{print $4; exit}}'); \
                 for k in $(seq 1 {n}); do \
                   ip -6 addr add $(python3 -I -c \"import ipaddress,sys; i=ipaddress.ip_interface(sys.argv[1]); \
                     print(f'{{i.network.network_address + 0x{side}00 + int(sys.argv[2])}}/{{i.network.prefixlen}}')\" $net $k) \
                     dev eth0 nodad; \
                 done; ip -6 addr show dev eth0",
                n = args.v6_addrs
            );
            let status = spawn(
                dev,
                Path::new("/bin/bash"),
                &["-c", &script],
                &[],
                &out,
                &format!("v6-addrs-{side}"),
            )?
            .wait()
            .await?;
            anyhow::ensure!(status.success(), "adding IPv6 addresses failed: {status}");
        }
    }
    if args.extra_addrs > 0 {
        for (side, dev) in [(1, &a), (2, &b)] {
            let script = format!(
                "set -e; ip link add extra0 type dummy; ip link set extra0 up; \
                 for k in $(seq 1 {}); do ip addr add 10.250.{side}.$k/32 dev extra0; done",
                args.extra_addrs
            );
            let status = spawn(
                dev,
                Path::new("/bin/bash"),
                &["-c", &script],
                &[],
                &out,
                &format!("extra-{side}"),
            )?
            .wait()
            .await?;
            anyhow::ensure!(status.success(), "adding extra addresses failed: {status}");
        }
    }
    std::fs::write(
        out.join("meta.json"),
        serde_json::json!({
            "cond": args.cond,
            "condition": describe(&cond),
            "after_switch": after.as_ref().map(describe),
            "relay_only": args.relay_only,
            "switch_at_s": args.switch_at,
            "seconds": args.seconds,
            "nat": args.nat,
            "tls": args.tls,
            "relay_cap": args.relay_cap,
            "extra_addrs": args.extra_addrs,
            "same_lan": args.same_lan,
            "v6_addrs": args.v6_addrs,
            "dual_stack": args.dual_stack,
            "fade_seed": args.fade_seed,
            "wander_seed": args.wander_seed,
            "cell": args.cell,
            "cell_start_ms": args.cell.as_ref().map(|_| args.cell_start),
            "ping": args.ping,
            "no_camera": args.no_camera,
            "camera_off_a": args.camera_off,
            "still_a": args.still,
            "gaps_a": args.gaps,
            "grant_a_ms": args.grant.map(|(min, max)| [min, max]),
            "downlink_b": args.downlink.map(|(mbit, ms)| [mbit, ms]),
            "download_b_s": args.download.map(|(from, to)| [from, to]),
            "start": args.start,
            "shaping": "egress of both a and b, one-way latency each",
        })
        .to_string(),
    )?;

    // Our relay, HTTP on 3340, or HTTPS on 3443 with `--tls` (relay protocol
    // v3; relay_urls must equal the URL the endpoints dial).
    let relay_ip = relay.ip().context("relay has no IPv4")?;
    let tls = if args.tls {
        Some(lab_certs(&out, relay_ip)?)
    } else {
        None
    };
    let (relay_url, relay_port) = match tls {
        Some(_) => (format!("https://{relay_ip}:{RELAY_TLS_PORT}"), RELAY_TLS_PORT),
        None => (format!("http://{relay_ip}:{RELAY_PORT}"), RELAY_PORT),
    };
    let relay_cfg = out.join("relay.toml");
    let mut relay_toml =
        format!("http_bind_addr = \"0.0.0.0:{RELAY_PORT}\"\nenable_metrics = false\nrelay_urls = [\"{relay_url}\"]\n");
    if let Some(certs) = &tls {
        relay_toml.push_str(&format!(
            "enable_quic_addr_discovery = true\n\n[tls]\ncert_mode = \"Manual\"\nhttps_bind_addr = \"0.0.0.0:{RELAY_TLS_PORT}\"\n\
             manual_cert_path = \"{}\"\nmanual_key_path = \"{}\"\n",
            certs.cert.display(),
            certs.key.display()
        ));
    }
    if let Some((rate, burst)) = args.relay_cap {
        relay_toml.push_str(&format!("\n[limits.client.rx]\nbytes_per_second = {rate}\n"));
        if let Some(burst) = burst {
            relay_toml.push_str(&format!("max_burst_bytes = {burst}\n"));
        }
    }
    std::fs::write(&relay_cfg, relay_toml)?;
    let cfg_path = relay_cfg.to_str().context("relay config path")?;
    let relay_args: &[&str] = if tls.is_some() {
        &["--config-path", cfg_path]
    } else {
        &["--dev", "--config-path", cfg_path]
    };
    let mut relay_proc = spawn(&relay, &args.relay, relay_args, &[], &out, "relay")?;
    wait_tcp(&a, relay_ip, relay_port)
        .await
        .context("relay not reachable")?;
    event(&out, "relay ready", serde_json::json!({}));

    let mut queues = Vec::new();
    for (name, dev, other) in [("a", &a, &b), ("b", &b, &a)] {
        // The lab's own delay, with the call's: ICMP crosses the same qdiscs
        // and routers as the call's packets.
        if args.ping {
            let target = other.ip().context("no IPv4 to ping")?.to_string();
            let ping_args = ["-D", "-n", "-i", "0.02", target.as_str()];
            queues.push(spawn(
                dev,
                Path::new("/usr/bin/ping"),
                &ping_args,
                &[],
                &out,
                &format!("ping-{name}"),
            )?);
        }
        queues.push(spawn(
            dev,
            Path::new("/bin/bash"),
            &["-c", QUEUE_LOOP],
            &[],
            &out,
            &format!("queue-{name}"),
        )?);
        if args.cond.ends_with("-fades") {
            let delay = match cond.jitter_ms {
                0 => format!("{}ms", cond.latency_ms),
                jitter => format!("{}ms {jitter}ms", cond.latency_ms),
            };
            let mut fades = FADE_LOOP.replace("{delay}", &delay);
            if let Some(seed) = args.fade_seed {
                // Assigning RANDOM seeds bash's generator; each side gets its own.
                let side = u32::from(name == "b");
                fades = format!("RANDOM={}; {fades}", u32::from(seed) * 2 + side);
            }
            queues.push(spawn(
                dev,
                Path::new("/bin/bash"),
                &["-c", &fades],
                &[],
                &out,
                &format!("fades-{name}"),
            )?);
        }
        if let Some((every, ms)) = args.outage {
            anyhow::ensure!(
                !args.cond.ends_with("-fades")
                    && !args.cond.ends_with("-wander")
                    && args.switch_at.is_none()
                    && args.cell.is_none(),
                "--outage sets the delay itself: not with -fades, -wander, --switch-at or --cell"
            );
            // It couldn't put the condition's burst loss back.
            anyhow::ensure!(cond.loss_pct == 0.0, "--outage needs --loss-pct 0");
            let mut delay = format!("{}ms", cond.latency_ms);
            if cond.jitter_ms > 0 {
                delay += &format!(" {}ms", cond.jitter_ms);
            }
            let outages = OUTAGE_LOOP
                .replace("{every}", &every.to_string())
                .replace("{secs}", &format!("{}.{:03}", ms / 1_000, ms % 1_000))
                .replace("{ms}", &ms.to_string())
                .replace("{delay}", &delay);
            queues.push(spawn(
                dev,
                Path::new("/bin/bash"),
                &["-c", &outages],
                &[],
                &out,
                &format!("outages-{name}"),
            )?);
        }
        if args.cond.ends_with("-wander") {
            let mut extra = String::new();
            if cond.jitter_ms > 0 {
                extra += &format!(" {}ms", cond.jitter_ms);
            }
            if cond.loss_pct > 0.0 {
                extra += &format!(" loss {}%", cond.loss_pct);
            }
            let mut wander = WANDER_LOOP
                .replace("{base}", &cond.latency_ms.to_string())
                .replace("{extra}", &extra);
            if let Some(seed) = args.wander_seed {
                let side = u32::from(name == "b");
                wander = format!("RANDOM={}; {wander}", u32::from(seed) * 2 + side);
            }
            queues.push(spawn(
                dev,
                Path::new("/bin/bash"),
                &["-c", &wander],
                &[],
                &out,
                &format!("wander-{name}"),
            )?);
        }
    }

    // `--cell`: the shell refuses packets over 1400 bytes and runs its own
    // interface at 1392, so both sides send no larger; it forwards from the
    // namespace it starts in, and runs as the user who ran sudo.
    let cell = match &args.cell {
        Some(name) => {
            let dir = args.cell_dir.join(name);
            anyhow::ensure!(
                dir.join("up-heavy-pdo").exists(),
                "no cellular trace at {}",
                dir.display()
            );
            let user = std::env::var("SUDO_USER").context("--cell runs mm-cellular as the user who ran sudo")?;
            for (side, dev) in [("a", &a), ("b", &b)] {
                let script = if side == "a" {
                    "set -e; ip link set dev eth0 mtu 1392; sysctl -qw net.ipv4.ip_forward=1"
                } else {
                    "set -e; ip link set dev eth0 mtu 1392"
                };
                let status = spawn(
                    dev,
                    Path::new("/bin/bash"),
                    &["-c", script],
                    &[],
                    &out,
                    &format!("cell-{side}"),
                )?
                .wait()
                .await?;
                anyhow::ensure!(status.success(), "cellular setup on {side} failed: {status}");
            }
            Some((dir, user))
        }
        None => None,
    };

    if let Some((from, to)) = args.download {
        let port = DOWNLOAD_PORT.to_string();
        queues.push(spawn(
            &relay,
            Path::new("/usr/bin/python3"),
            &["-I", "-c", DOWNLOAD_SERVER, &port],
            &[],
            &out,
            "download-server",
        )?);
        wait_tcp(&b, relay_ip, DOWNLOAD_PORT)
            .await
            .context("download server not reachable")?;
        let (ip, from, to) = (relay_ip.to_string(), from.to_string(), to.to_string());
        queues.push(spawn(
            &b,
            Path::new("/usr/bin/python3"),
            &["-I", "-c", DOWNLOAD_CLIENT, &ip, &port, &from, &to],
            &[],
            &out,
            "download-b",
        )?);
    }

    let seconds = args.seconds.to_string();
    let camera_never = (args.seconds + 60).to_string();
    let mut sides = Vec::new();
    for (name, dev) in [("a", &a), ("b", &b)] {
        let home = out.join(format!("home-{name}"));
        std::fs::create_dir_all(&home)?;
        let mut env = vec![
            ("IDFON_RELAY_URLS", relay_url.clone()),
            ("IDFON_HOME", home.display().to_string()),
            ("HOME", home.display().to_string()),
        ];
        if args.relay_only {
            env.push(("IDFON_RELAY_ONLY", "1".into()));
        }
        if let Some(certs) = &tls {
            env.push(("IDFON_RELAY_CA_FILE", certs.ca.display().to_string()));
        }
        let mut pair_args = vec!["--name", name, "--dir", out.to_str().unwrap(), "--seconds", &seconds];
        if let Some(content) = &args.content {
            pair_args.extend(["--content", content.to_str().context("content path")?]);
        }
        if let Some(audio) = &args.audio {
            pair_args.extend(["--audio", audio.as_str()]);
        }
        if args.no_camera {
            // The camera turns on after the call ends.
            pair_args.extend(["--camera-at", &camera_never]);
        }
        if let (Some(off), "a") = (&args.camera_off, name) {
            pair_args.extend(["--camera-off", off.as_str()]);
        }
        if let (Some(still), "a") = (&args.still, name) {
            pair_args.extend(["--still", still.as_str()]);
        }
        if let (Some(gaps), "a") = (&args.gaps, name) {
            pair_args.extend(["--gaps", gaps.as_str()]);
        }
        if let Some(start) = &args.start {
            pair_args.extend(["--start", start.as_str()]);
        }
        match (&cell, name) {
            (Some((dir, user)), "a") => sides.push(spawn_cell(dev, dir, user, &args, &pair_args, &env, &out)?),
            _ => sides.push(spawn(dev, &args.pair, &pair_args, &env, &out, name)?),
        }
    }
    event(&out, "pair started", serde_json::json!({}));

    if let (Some(at), Some(lte), Some(after)) = (args.switch_at, lte.as_ref(), after) {
        tokio::time::sleep(Duration::from_secs(at)).await;
        event(&out, "switch begin", serde_json::json!({}));
        let iface = a.iface("eth0").context("eth0")?;
        iface.replug(lte.id()).await?;
        a.iface("eth0")
            .context("eth0")?
            .set_condition(after, LinkDirection::Egress)
            .await?;
        event(&out, "switch done", serde_json::json!({}));
    }

    let deadline = Duration::from_secs(args.seconds + 90);
    let mut failed = Vec::new();
    for (name, side) in ["a", "b"].into_iter().zip(&mut sides) {
        match tokio::time::timeout(deadline, side.wait()).await {
            Ok(status) => {
                let status = status?;
                if !status.success() {
                    eprintln!("side {name} exited with {status}");
                    failed.push(name);
                }
            }
            Err(_) => {
                eprintln!("side {name} timed out; killing");
                end_side(side).await;
                failed.push(name);
            }
        }
    }
    event(&out, "pair done", serde_json::json!({ "failed": failed }));
    for queue in &mut queues {
        let _ = queue.kill().await;
    }
    if let Some((from, to)) = args.download {
        // Without it the call was a clean one, and would read as a pass.
        let rows = std::fs::read_to_string(out.join("download-b.out"))?;
        let ran = rows
            .lines()
            .filter_map(|row| row.split(' ').nth(2)?.parse::<u64>().ok())
            .filter(|kbps| *kbps >= 1_000)
            .count() as u64;
        let wanted = (to.min(args.seconds) - from.min(args.seconds)) * 8 / 10;
        anyhow::ensure!(
            ran >= wanted,
            "the download ran for {ran} s of {wanted} or more: see download-b.log"
        );
    }
    let _ = relay_proc.kill().await;
    // What crossed the relay, both ways: a direct call's media should not.
    spawn(
        &relay,
        Path::new("/bin/bash"),
        &[
            "-c",
            "cat /sys/class/net/eth0/statistics/rx_bytes /sys/class/net/eth0/statistics/tx_bytes",
        ],
        &[],
        &out,
        "relay-bytes",
    )?
    .wait()
    .await?;
    // A hung side writes no result: fail the run so a campaign notices.
    anyhow::ensure!(
        failed.is_empty(),
        "side(s) {failed:?} failed; their results are missing"
    );
    Ok(())
}

/// Each uplink's qdisc stats every 50 ms: `<wall ms> <tc -s -j json>`. The
/// tbf child (handle 10:) is the bottleneck; its backlog is the queue. Also
/// `tcp <wall ms> <bytes>`: the Send-Q of this side's TCP connections to the
/// relay, where a relayed call queues above the tbf.
const QUEUE_LOOP: &str =
    "while :; do t=$(date +%s%3N); printf '%s ' $t; tc -s -j qdisc show dev eth0 | tr -d '\\n'; echo; \
    echo \"tcp $t $(ss -tnH '( dport = :3340 )' | awk '{s+=$3} END {print s+0}')\"; sleep 0.05; done";

/// A `-fades` condition's fades on one side's uplink: every 4-12 s, all
/// of its packets are lost for 150-450 ms. Prints `fade <wall ms> <ms>` for
/// each. `tc qdisc change` on the netem root keeps its tbf child.
const FADE_LOOP: &str = "while :; do sleep $((4 + RANDOM % 9)).$((RANDOM % 10)); ms=$((150 + RANDOM % 301)); \
    t=$(date +%s%3N); tc qdisc change dev eth0 root handle 1: netem delay {delay} loss 100%; \
    sleep 0.$(printf %03d $ms); tc qdisc change dev eth0 root handle 1: netem delay {delay}; echo \"fade $t $ms\"; done";

/// `--outage EVERY:MS` on one side's uplink: all of its packets are lost for MS
/// milliseconds, EVERY seconds after the last time (both sides at once, as each
/// runs this). Prints `outage <wall ms> <ms>` for each. Longer than a fade, so past
/// what the audio decoder waits for a missing packet.
const OUTAGE_LOOP: &str = "while :; do sleep {every}; t=$(date +%s%3N); \
    tc qdisc change dev eth0 root handle 1: netem delay {delay} loss 100%; sleep {secs}; \
    tc qdisc change dev eth0 root handle 1: netem delay {delay}; echo \"outage $t {ms}\"; done";

/// A `-wander` condition's uplink delay: `{base}` ms plus 16-26 ms held
/// 0.3-1.5 s at a time, and one step in ten a dip to `{base}` ms for
/// 100-200 ms (the dips set the viewer's baseline). A phone's cellular uplink
/// read 10-30 ms on 95% of its ticks (2026-12-12) and never the rate's 30 ms
/// overuse threshold; the wander alone doesn't either. Prints `wander <wall
/// ms> <extra ms>` at each change. `rate 1000mbit` keeps packets in order as
/// the delay falls; `tc qdisc change` on the netem root keeps its tbf child.
/// `{extra}` carries the condition's jitter and loss (`--jitter-ms`,
/// `--loss-pct`), which a change would otherwise reset.
const WANDER_LOOP: &str = "while :; do if [ $((RANDOM % 10)) -eq 0 ]; then w=0; ms=$((100 + RANDOM % 101)); \
    else w=$((16 + RANDOM % 11)); ms=$((300 + RANDOM % 1201)); fi; \
    tc qdisc change dev eth0 root handle 1: netem delay $(({base} + w))ms{extra} rate 1000mbit; \
    echo \"wander $(date +%s%3N) $w\"; sleep $((ms / 1000)).$(printf %03d $((ms % 1000))); done";

/// `--download`: sends zeros to whoever connects, until they close.
const DOWNLOAD_SERVER: &str = "
import socket, sys, threading
def send(c):
    try:
        while True: c.sendall(bytes(1 << 16))
    except OSError: c.close()
s = socket.create_server(('0.0.0.0', int(sys.argv[1])))
while True: threading.Thread(target=send, args=(s.accept()[0],), daemon=True).start()
";

/// `b`'s end: from the first to the second second after the call's processes
/// start, read as fast as it comes. Prints `download <wall ms> <kbit/s>` once a second.
const DOWNLOAD_CLIENT: &str = "
import socket, sys, time
ip, port, start, end = sys.argv[1], *map(int, sys.argv[2:])
t0 = time.time(); time.sleep(start)
c = socket.create_connection((ip, port)); got = 0; mark = time.time()
while time.time() - t0 < end:
    got += len(c.recv(1 << 18)); now = time.time()
    if now - mark >= 1:
        print('download', int(now * 1000), int(got * 8 / (now - mark) / 1000), flush=True); got = 0; mark = now
c.close()
";

/// The relay's certificate and key, and the CA the endpoints trust (`--tls`).
struct LabCerts {
    cert: PathBuf,
    key: PathBuf,
    ca: PathBuf,
}

/// A throwaway CA and a relay certificate for `ip`, made with the VM's
/// openssl into `out/relay-tls` (lab-only; deleted with the run).
fn lab_certs(out: &Path, ip: Ipv4Addr) -> Result<LabCerts> {
    let dir = out.join("relay-tls");
    std::fs::create_dir_all(&dir)?;
    let path = |name: &str| dir.join(name).display().to_string();
    std::fs::write(
        dir.join("relay.ext"),
        format!(
            "subjectAltName=IP:{ip}\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n\
             extendedKeyUsage=serverAuth\n"
        ),
    )?;
    let ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"];
    let steps: Vec<Vec<String>> = vec![
        [&["req", "-x509"][..], &ec, &["-days", "2", "-subj", "/CN=idfon lab CA"]]
            .concat()
            .into_iter()
            .map(String::from)
            .chain(["-keyout".into(), path("ca.key"), "-out".into(), path("ca.pem")])
            .collect(),
        [&["req"][..], &ec, &["-subj", "/CN=relay"]]
            .concat()
            .into_iter()
            .map(String::from)
            .chain(["-keyout".into(), path("relay.key"), "-out".into(), path("relay.csr")])
            .collect(),
        ["x509", "-req", "-days", "2", "-CAcreateserial"]
            .into_iter()
            .map(String::from)
            .chain([
                "-in".into(),
                path("relay.csr"),
                "-CA".into(),
                path("ca.pem"),
                "-CAkey".into(),
                path("ca.key"),
                "-extfile".into(),
                path("relay.ext"),
                "-out".into(),
                path("relay.crt"),
            ])
            .collect(),
    ];
    for step in &steps {
        let status = std::process::Command::new("openssl")
            .args(step)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("openssl")?;
        if !status.success() {
            bail!("openssl {} failed", step[0]);
        }
    }
    Ok(LabCerts {
        cert: dir.join("relay.crt"),
        key: dir.join("relay.key"),
        ca: dir.join("ca.pem"),
    })
}

fn spawn(
    dev: &Device,
    bin: &Path,
    args: &[&str],
    env: &[(&str, String)],
    out: &Path,
    name: &str,
) -> Result<tokio::process::Child> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(out.join(format!("{name}.out")))?))
        .stderr(Stdio::from(File::create(out.join(format!("{name}.log")))?))
        .kill_on_drop(true);
    for (key, value) in env {
        cmd.env(key, value);
    }
    dev.spawn_command(cmd).with_context(|| format!("spawn {name}"))
}

/// Ends a side that ran past its time. A cell side is sudo around
/// mm-cellular, and sudo can't pass SIGKILL on: the shell and the call in it
/// would be orphaned. So every side gets SIGTERM first (sudo relays it, and
/// the shell ends what it runs and removes its NAT rules), then SIGKILL if it
/// is still there 5 s later.
async fn end_side(side: &mut tokio::process::Child) {
    if let Some(pid) = side.id() {
        let term = tokio::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await;
        if term.is_ok_and(|s| s.success()) && tokio::time::timeout(Duration::from_secs(5), side.wait()).await.is_ok() {
            return;
        }
    }
    let _ = side.kill().await;
}

/// Side `a` inside CellReplay's shell: `mm-cellular` as `user` (it refuses
/// root), replaying `dir`'s traces from `--cell-start`, around a script that
/// sets the call's environment (the shell passes its own on) and execs
/// video_pair into `a.out` and `a.log`. The script keeps video_pair's flags
/// out of the shell's option parsing; the shell's own lines go to
/// `cell-shell.out` and `cell-shell.log`.
fn spawn_cell(
    dev: &Device,
    dir: &Path,
    user: &str,
    args: &Args,
    pair_args: &[&str],
    env: &[(&str, String)],
    out: &Path,
) -> Result<tokio::process::Child> {
    use std::os::unix::fs::PermissionsExt;
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let mut line = String::from("exec env");
    for (key, value) in env {
        line += &format!(" {key}={}", quote(value));
    }
    line += &format!(" {}", quote(args.pair.to_str().context("pair path")?));
    for arg in pair_args {
        line += &format!(" {}", quote(arg));
    }
    for (fd, file) in [("", "a.out"), ("2", "a.log")] {
        line += &format!(" {fd}>{}", quote(out.join(file).to_str().context("out path")?));
    }
    let script = out.join("side-a.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{line}\n"))?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let trace = |file: &str| dir.join(file).display().to_string();
    let shell_args = vec![
        "-u".to_string(),
        user.to_string(),
        "/usr/local/bin/mm-cellular".to_string(),
        // The shell's own arguments, counting itself; the command follows.
        "9".to_string(),
        trace("up-delay-light-pdo"),
        trace("down-delay-light-pdo"),
        trace("up-heavy-pdo"),
        trace("down-heavy-pdo"),
        format!("--psize-latency-offset-up={}", trace("latency-offset-up")),
        format!("--psize-latency-offset-down={}", trace("latency-offset-down")),
        format!("--start-timestamp={}", args.cell_start),
        script.display().to_string(),
    ];
    let shell_args: Vec<&str> = shell_args.iter().map(String::as_str).collect();
    spawn(dev, Path::new("/usr/bin/sudo"), &shell_args, &[], out, "cell-shell")
}

async fn wait_tcp(dev: &Device, ip: Ipv4Addr, port: u16) -> Result<()> {
    dev.spawn(async move |_| {
        for _ in 0..100 {
            if tokio::net::TcpStream::connect((ip, port)).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("no answer on {port} after 10 s")
    })?
    .await?
}

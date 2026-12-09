//! A 1:1 call between two identity endpoints: what `idfon send <peer>
//! --stream` and `idfon recv --stream` do between two daemons
//! (`stream_to_peer` and `answer_to_wav`), over 127.0.0.1 with no relay
//! (loopback: a test binary may not reach the machine's LAN addresses).
//!
//! WARNING: Regression Zone. CLI 1:1 calls never connected from 2026-11-28
//! to 2026-12-03: the caller dialed from a throwaway endpoint, and the answer
//! accepts only endpoint ids it knows (contacts or `--from`), so it never
//! picked the call up. No test dialed a real answer. Check: this test, and
//! the 1:1 halves of idfon-sdk `scripts/stream-e2e.sh` and `video-e2e.sh`.

use std::{path::Path, time::Duration};

use idfon_core::transport::IrohTransport;

fn write_tone(path: &Path, seconds: f32) {
    let rate = 48_000u32;
    let samples: Vec<i16> = (0..(rate as f32 * seconds) as usize)
        .map(|i| {
            let t = i as f32 / rate as f32;
            ((t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * 32767.0) as i16
        })
        .collect();
    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

#[test]
fn a_call_from_the_callers_identity_endpoint_is_answered() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_default())
        .with_test_writer()
        .try_init();
    // Direct paths only: the caller dials the callee's loopback address.
    idfon_core::relay::set_parameter_override(idfon_core::relay::RelayConfig::disabled());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Each side is a daemon's identity endpoint with its accept loop running
    // (the loop hands MoQ connections to the answer's side channel).
    let (caller, callee) = runtime.block_on(async {
        let caller = IrohTransport::builder().spawn().await.unwrap();
        let callee = IrohTransport::builder().spawn().await.unwrap();
        (caller, callee)
    });
    let callee_endpoint = callee.transport().endpoint();
    let port = callee_endpoint
        .bound_sockets()
        .into_iter()
        .find(|socket| socket.is_ipv4())
        .expect("an IPv4 socket")
        .port();
    let callee_addr = iroh::EndpointAddr::from_parts(
        callee_endpoint.id(),
        [iroh::TransportAddr::Ip(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            port,
        )))],
    );
    let callee_addr = serde_json::to_string(&callee_addr).unwrap();
    let caller_id = caller.transport().endpoint().id().to_string();

    let dir = std::env::temp_dir().join(format!("idfon-one-to-one-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let tone = dir.join("tone.wav");
    let out = dir.join("heard.wav");
    write_tone(&tone, 2.0);

    // The callee answers only the caller's identity endpoint, as `recv
    // --stream --from` and the contacts-only default do.
    let answering = std::sync::Arc::clone(callee.transport());
    let answer = std::thread::spawn({
        let out = out.clone();
        move || idfon_media::live::answer_to_wav(answering, &out, 4, 20, &[caller_id])
    });
    // Let the answer register its side channel before the dial.
    std::thread::sleep(Duration::from_millis(500));
    let held = idfon_media::live::stream_to_peer(
        std::sync::Arc::clone(caller.transport()),
        &tone,
        true,
        &callee_addr,
        Some(6),
    );
    let stats = answer.join().unwrap().expect("the callee answers the caller");
    let held = held.expect("the dial connects");
    println!("held = {held} ms, stats = {stats:?}");
    assert!(stats.packets > 0, "no audio frames arrived: {stats:?}");
    assert!(stats.duration_ms >= 1_000, "too little audio: {stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

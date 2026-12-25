//! Repro: a remote restarts on a new address (same key) while we hold a
//! connection to its old one. Do new connections to it still go through?
//!
//! Found in a real group call (2026-12-08): the phone that slept through the
//! other phone's relaunch could not reach it for ~50 s, on every protocol,
//! while the relaunched phone reached it at once. iroh sent every new
//! connection's handshake only to the remote's selected path, its old
//! address. Fixed in our iroh fork; the fork's regression tests are
//! `connect_after_remote_restart_with_stale_connection` and
//! `stale_selected_path_reselected_when_its_connection_closes`.
//!
//! `IDFON_RELAY_URLS=none cargo run -p idfon-core --example stale_path --
//!  [--b1 v6|v4] [--b2-port same|new] [--dial-in none|once|every]
//!  [--wait-after-kill SECS] [--hold-side]`
//!
//! A (the phone that slept) and B (the phone that relaunched) are real
//! `IrohTransport`s on loopback, no relay. B runs as a child process so it
//! can die without a goodbye (SIGKILL), as a suspended or relaunched phone
//! does.
//!
//! 1. A talks to B1 over `[::1]` (`--b1 v6`, default) or `127.0.0.1` for 2 s,
//!    and keeps the connection, as the daemon does.
//! 2. B1 is killed. B2 starts with the same key, on a new port (default) or
//!    the same one, and sends A messages over IPv4: none, one (`once`,
//!    default), or one every 10 s (`every`, like a room call's controls).
//! 3. A sends B2 messages, with B2's correct address, until two succeed.
//!
//! `--hold-side`: A also holds an idle connection to B1 on another ALPN, as
//! gossip or a call's media session does; nothing on A closes it but
//! iroh's idle timeout. Before the fix, `--hold-side --dial-in every` never
//! reached B2 (188 s); `--hold-side` alone took 35 s.
//!
//! `RUST_LOG=iroh::socket::remote_map=trace` shows where A sends B2's
//! handshake.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    process::Stdio,
    time::{Duration, Instant},
};

use idfon_core::transport::{IrohTransport, MessageTransport, Node, TransportError};
use idfon_protocol::{AckStatus, MessageAck, MessageContent, MessageEnvelope, PeerAuth};
use iroh::{EndpointAddr, EndpointId, TransportAddr};
use tokio::io::{AsyncBufReadExt, BufReader};

const B_KEY: [u8; 32] = [7; 32];
const SIDE_ALPN: &[u8] = b"idfon-repro/side/1";
const A_PORT: u16 = 47_100;
const B_PORT: u16 = 47_101;
const B_NEW_PORT: u16 = 47_102;

fn message(id: &str) -> MessageEnvelope {
    MessageEnvelope {
        device_set: None,
        group_digest: None,
        levels: None,
        message_id: id.into(),
        sender: PeerAuth {
            peer_id: "peer".into(),
            endpoint_id: "endpoint".into(),
            signature: "sig".into(),
        },
        content: MessageContent::Text { text: "hello".into() },
        idempotency_key: format!("key-{id}"),
        capability_ticket: None,
        conversation: None,
        trace: None,
        telemetry: None,
        context: None,
        introduction: None,
        swap: None,
    }
}

fn loopback(id: EndpointId, port: u16) -> EndpointAddr {
    EndpointAddr::from_parts(id, [TransportAddr::Ip(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))])
}

fn loopback_v6(id: EndpointId, port: u16) -> EndpointAddr {
    EndpointAddr::from_parts(id, [TransportAddr::Ip(SocketAddr::from((Ipv6Addr::LOCALHOST, port)))])
}

async fn node(key: Option<[u8; 32]>, port: u16) -> Node {
    let mut builder = IrohTransport::builder().port(port);
    if let Some(key) = key {
        builder = builder.secret_key(key);
    }
    builder
        .spawn_with(|message, _remote| async move {
            Ok::<_, TransportError>(MessageAck {
                message_id: message.message_id,
                status: AckStatus::Accepted,
                levels: None,
            })
        })
        .await
        .expect("bind")
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|candidate| candidate == name)
        .and_then(|at| args.get(at + 1).cloned())
}

/// Child: B. Prints `ADDR <id>`, optionally sends A one message, then waits
/// to be killed.
async fn run_b(args: &[String]) {
    let port: u16 = arg(args, "--port").and_then(|p| p.parse().ok()).expect("--port");
    let b = node(Some(B_KEY), port).await;
    let (side_tx, mut side_rx) = tokio::sync::mpsc::channel(8);
    let _side = b.add_side_channel(SIDE_ALPN, side_tx);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(connection) = side_rx.recv().await {
            held.push(connection);
        }
    });
    println!("ADDR {}", b.endpoint().id());
    if let Some(a) = arg(args, "--dial") {
        let a: EndpointId = a.parse().expect("--dial id");
        let every = args.iter().any(|arg| arg == "--every");
        for i in 1.. {
            let started = Instant::now();
            let result = MessageTransport::send(&*b, &loopback(a, A_PORT), &message(&format!("from-b-{i}"))).await;
            println!(
                "DIALED #{i} {:?} {}ms",
                result.map(|ack| ack.status),
                started.elapsed().as_millis()
            );
            if !every {
                break;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }
    std::future::pending::<()>().await;
}

struct Child {
    process: tokio::process::Child,
    id: EndpointId,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}

async fn spawn_b(port: u16, dial: Option<EndpointId>, every: bool) -> Child {
    let mut command = tokio::process::Command::new(std::env::current_exe().expect("exe"));
    command
        .args(["--role", "b", "--port", &port.to_string()])
        .env("RUST_LOG", "warn")
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dial) = dial {
        command.args(["--dial", &dial.to_string()]);
    }
    if every {
        command.arg("--every");
    }
    let mut process = command.spawn().expect("spawn b");
    let mut lines = BufReader::new(process.stdout.take().expect("stdout")).lines();
    let line = lines.next_line().await.expect("read").expect("ADDR line");
    let id = line.strip_prefix("ADDR ").expect("ADDR").parse().expect("id");
    Child { process, id, lines }
}

async fn run_a(args: &[String]) {
    let b1_v6 = arg(args, "--b1").as_deref() != Some("v4");
    let b2_port = match arg(args, "--b2-port").as_deref() {
        Some("same") => B_PORT,
        _ => B_NEW_PORT,
    };
    let dial_in = arg(args, "--dial-in").unwrap_or_else(|| "once".into());
    let wait_after_kill: u64 = arg(args, "--wait-after-kill").and_then(|s| s.parse().ok()).unwrap_or(0);
    let hold_side = args.iter().any(|a| a == "--hold-side");
    println!(
        "== b1={} b2_port={b2_port} dial_in={dial_in} wait_after_kill={wait_after_kill}s hold_side={hold_side}",
        if b1_v6 { "v6" } else { "v4" }
    );

    let a = node(None, A_PORT).await;
    let mut b1 = spawn_b(B_PORT, None, false).await;
    let b1_addr = if b1_v6 {
        loopback_v6(b1.id, B_PORT)
    } else {
        loopback(b1.id, B_PORT)
    };
    for i in 1..=5 {
        let started = Instant::now();
        let ack = MessageTransport::send(&*a, &b1_addr, &message(&format!("to-b1-{i}"))).await;
        println!(
            "[A] to B1 {:?}: {:?} in {}ms",
            b1_addr.ip_addrs().next(),
            ack.map(|ack| ack.status),
            started.elapsed().as_millis()
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    let _side = if hold_side {
        let connection = a
            .endpoint()
            .connect(b1_addr.clone(), SIDE_ALPN)
            .await
            .expect("side connect");
        println!("[A] side connection to B1 open");
        tokio::time::sleep(Duration::from_secs(1)).await;
        Some(connection)
    } else {
        None
    };

    b1.process.kill().await.expect("kill b1");
    let killed = Instant::now();
    let at = move || format!("t={:5.1}s", killed.elapsed().as_secs_f64());
    println!("[A] {} B1 killed (SIGKILL); A still holds its connection to it", at());
    tokio::time::sleep(Duration::from_secs(wait_after_kill)).await;

    let dial = (dial_in != "none").then(|| a.endpoint().id());
    let mut b2 = spawn_b(b2_port, dial, dial_in == "every").await;
    assert_eq!(b2.id, b1.id, "same key, same endpoint id");
    println!("[A] {} B2 up on :{b2_port}", at());
    if dial.is_some() {
        let line = b2.lines.next_line().await.expect("read").unwrap_or_default();
        println!("[B2] {} {line} (B2 -> A over 127.0.0.1)", at());
        let mut lines = b2.lines;
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                println!("[B2] {} {line}", at());
            }
        });
    }

    let target = loopback(b2.id, b2_port);
    let mut ok = 0;
    for i in 1.. {
        let started = Instant::now();
        let result = MessageTransport::send(&*a, &target, &message(&format!("to-b2-{i}"))).await;
        println!(
            "[A] {} to B2 :{b2_port} #{i}: {:?} in {:.1}s",
            at(),
            result.as_ref().map(|ack| &ack.status),
            started.elapsed().as_secs_f64()
        );
        if result.is_ok() {
            ok += 1;
            if ok == 2 {
                break;
            }
        }
        if killed.elapsed() > Duration::from_secs(180) {
            println!("[A] {} gave up", at());
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = b2.process.kill().await;
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().collect();
    match arg(&args, "--role").as_deref() {
        Some("b") => run_b(&args).await,
        _ => run_a(&args).await,
    }
}

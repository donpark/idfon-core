//! User-side ALPN relay for the MCP transport binding (milestone 2).
//!
//! The daemon stays generic: it knows "ALPN `idfon/mcp/1` → spawn a configured
//! local command" and "peer bi-stream ↔ local Unix socket", and nothing else.
//! It never parses MCP, and the only MCP-shaped token here is the ALPN itself.
//!
//! - Inbound: a peer dials this daemon; if the peer's endpoint has been granted
//!   `mcp.transport`, the bi-stream is spliced to `IDFON_MCP_COMMAND`'s stdio.
//! - Outbound: `mcp.listen` opens a per-peer Unix socket that a local process
//!   (the `idfon-mcp connect --uds` shim) connects to; the daemon dials the
//!   peer and splices, after checking this daemon's own `mcp.transport` grant.

use std::{
    process::Stdio,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use idfon_core::transport::{pump, IrohTransport, TransportManager};
use idfon_protocol::{Capability, ErrorCode, Request, Response};
use iroh::EndpointAddr;
use tokio::process::Command;

use crate::{error_response, has_grant, request_text, resolved_identity_id, success, Store, TransportMode};

pub const MCP_ALPN: &[u8] = idfon_core::alpn::MCP;

/// Sessions served at once to one endpoint, and to all of an identity's
/// peers. Each is a process on this machine.
const SESSIONS_PER_PEER: usize = 4;
const SESSIONS: usize = 16;

/// How soon a session ends once its permission is gone.
const GRANT_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// How long an admitted peer has to open its stream; it holds a session.
const STREAM_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The endpoints with a session open, one entry per session.
type Sessions = Arc<Mutex<Vec<String>>>;

/// One session's place in [`Sessions`]; dropping it frees the place.
struct Place(Sessions, String);

impl Place {
    fn take(sessions: &Sessions, remote: &str) -> Option<Self> {
        let mut open = sessions.lock().expect("mcp sessions poisoned");
        if open.len() >= SESSIONS || open.iter().filter(|held| *held == remote).count() >= SESSIONS_PER_PEER {
            return None;
        }
        open.push(remote.to_owned());
        Some(Self(Arc::clone(sessions), remote.to_owned()))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = self.0.lock().expect("mcp sessions poisoned");
        if let Some(at) = open.iter().position(|held| *held == self.1) {
            open.swap_remove(at);
        }
    }
}

/// Runs the configured MCP command for a peer, without the daemon's own
/// credentials: its environment can hold API keys and the edge's tokens, and
/// the peer drives what runs (security review M7).
fn served_command(command: &str) -> Command {
    let mut served = Command::new("sh");
    served
        .arg("-c")
        .arg(command)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(idfon_config::passes_to_commands)));
    served
}

/// Registers the inbound relay on one identity's transport. Called once per
/// identity at daemon startup; the served command is resolved per connection
/// so `mcp.configure` takes effect without re-registering the ALPN.
pub async fn spawn_inbound(manager: Arc<TransportManager>, store: Arc<Mutex<Store>>, identity: String) {
    let Some(transport) = manager.current(&identity) else {
        return;
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let side = transport.add_side_channel(MCP_ALPN, tx);
    let sessions = Sessions::default();
    tokio::spawn(async move {
        // Held for the task's lifetime: dropping it unregisters the ALPN.
        let _side = side;
        while let Some(connection) = rx.recv().await {
            let store = Arc::clone(&store);
            let identity = identity.clone();
            let sessions = Arc::clone(&sessions);
            tokio::spawn(async move {
                if let Err(error) = inbound(connection, &store, &identity, &sessions).await {
                    tracing::warn!(target: "idfon.daemon", error = %error, "mcp inbound ended");
                }
            });
        }
    });
}

async fn inbound(
    connection: iroh::endpoint::Connection,
    store: &Arc<Mutex<Store>>,
    identity: &str,
    sessions: &Sessions,
) -> Result<()> {
    let remote = connection.remote_id().to_string();
    if !inbound_allowed(store, identity, &remote) {
        connection.close(1u32.into(), b"mcp.transport not granted");
        return Ok(());
    }
    let command = store.lock().expect("store mutex poisoned").configured_mcp_command();
    let Some(command) = command else {
        connection.close(2u32.into(), b"mcp server not configured");
        return Ok(());
    };
    let Some(_place) = Place::take(sessions, &remote) else {
        tracing::warn!(target: "idfon.daemon", peer = %remote, "mcp session refused: too many open");
        connection.close(3u32.into(), b"too many mcp sessions");
        return Ok(());
    };
    let (send, recv) = tokio::time::timeout(STREAM_WAIT, connection.accept_bi())
        .await
        .context("no bi-stream in time")?
        .context("accept bi-stream")?;
    let mut child = served_command(&command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawn local MCP server: {command}"))?;
    let child_stdin = child.stdin.take().expect("piped stdin");
    let child_stdout = child.stdout.take().expect("piped stdout");
    let mut up = tokio::spawn(pump(recv, child_stdin));
    let mut down = tokio::spawn(pump(child_stdout, send));
    // Who ran it and when, for the owner's log.
    tracing::info!(target: "idfon.daemon", peer = %remote, identity, "mcp session opened");
    let revoked = async {
        while inbound_allowed(store, identity, &remote) {
            tokio::time::sleep(GRANT_CHECK).await;
        }
    };
    let mut ended = "closed";
    tokio::select! {
        _ = &mut up => down.abort(),
        _ = &mut down => up.abort(),
        () = revoked => {
            ended = "revoked";
            up.abort();
            down.abort();
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    tracing::info!(target: "idfon.daemon", peer = %remote, identity, ended, "mcp session ended");
    connection.close(0u32.into(), b"mcp session closed");
    Ok(())
}

/// Inbound authorization: map the remote endpoint id to a known peer's subject
/// (public key) and require `mcp.transport` for this identity.
fn inbound_allowed(store: &Arc<Mutex<Store>>, identity: &str, remote_endpoint_id: &str) -> bool {
    let state = store.lock().expect("store mutex poisoned");
    let subject = state
        .peers
        .iter()
        .find(|peer| peer.identity == identity && peer.knows_endpoint(remote_endpoint_id))
        .map(|peer| peer.id.clone());
    subject.is_some_and(|subject| has_grant(&state, identity, &subject, &Capability::McpTransport))
}

/// `mcp.listen` — opens `<data_dir>/mcp/<peer>.sock`, waiting for one local
/// connection. Outbound authorization checks this daemon's own grant.
pub fn listen(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return crate::transport_not_ready(request);
    };
    let method = &request.method;
    let identity = resolved_identity_id(request, store);
    let Some(reference) = request_text(&request.params, "to") else {
        return error_response(
            request.id.clone(),
            method,
            ErrorCode::InvalidRequest,
            "to is required".into(),
            false,
        );
    };
    let (peer_id, endpoint_addr, data_dir) = {
        let state = store.lock().expect("store mutex poisoned");
        let Some(peer) = state.peers.iter().find(|peer| {
            peer.identity == identity
                && (peer.id == reference
                    || peer.name == reference
                    || peer.knows_endpoint(&reference)
                    || peer.aliases.iter().any(|alias| alias == &reference))
        }) else {
            return error_response(
                request.id.clone(),
                method,
                ErrorCode::InvalidRequest,
                "peer not found".into(),
                false,
            );
        };
        let Some(address) = crate::dialable(peer).endpoint_addr else {
            return error_response(
                request.id.clone(),
                method,
                ErrorCode::InvalidRequest,
                "peer has no endpoint address".into(),
                false,
            );
        };
        if !has_grant(&state, &identity, &peer.id, &Capability::McpTransport) {
            return error_response(
                request.id.clone(),
                method,
                ErrorCode::CapabilityDenied,
                "mcp.transport not granted for peer".into(),
                false,
            );
        }
        (peer.id.clone(), address, state.data_dir.clone())
    };
    let target: EndpointAddr = match serde_json::from_str(&endpoint_addr) {
        Ok(target) => target,
        Err(error) => {
            return error_response(
                request.id.clone(),
                method,
                ErrorCode::InvalidRequest,
                format!("invalid peer endpoint address: {error}"),
                false,
            )
        }
    };
    let TransportMode::Iroh(manager) = transport.as_ref() else {
        return error_response(
            request.id.clone(),
            method,
            ErrorCode::InvalidRequest,
            "mcp relay requires the iroh transport".into(),
            false,
        );
    };
    let directory = data_dir.join("mcp");
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return error_response(request.id.clone(), method, ErrorCode::Internal, error.to_string(), true);
    }
    let path = directory.join(format!("{}.sock", peer_socket_name(&peer_id)));
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => return error_response(request.id.clone(), method, ErrorCode::Internal, error.to_string(), true),
    };
    let manager = Arc::clone(manager);
    let identity = identity.clone();
    let cleanup = path.clone();
    tokio::spawn(async move {
        match listener.accept().await {
            Ok((stream, _)) => {
                if let Err(error) = outbound(manager, identity, target, stream).await {
                    tracing::warn!(target: "idfon.daemon", error = %error, "mcp outbound ended");
                }
            }
            Err(error) => {
                tracing::warn!(target: "idfon.daemon", error = %error, "mcp accept failed")
            }
        }
        let _ = std::fs::remove_file(&cleanup);
    });
    success(
        request,
        serde_json::json!({"socket": path, "peer": peer_id, "direction": "outbound"}),
    )
}

/// Short, stable socket filename: a full public key plus the data dir
/// overflows `SUN_LEN` (104 bytes) in real sandbox paths.
fn peer_socket_name(peer_id: &str) -> String {
    let digest = blake3::hash(peer_id.as_bytes()).to_hex();
    digest[..16].to_owned()
}

async fn outbound(
    manager: Arc<TransportManager>,
    identity: String,
    target: EndpointAddr,
    stream: tokio::net::UnixStream,
) -> Result<()> {
    let Some(transport): Option<Arc<IrohTransport>> = manager.current(&identity) else {
        anyhow::bail!("no transport for identity {identity}");
    };
    let (connection, send, recv) = transport
        .open_bi_stream(&target, MCP_ALPN)
        .await
        .context("dial peer on idfon/mcp/1")?;
    let (uds_read, uds_write) = stream.into_split();
    let _ = tokio::join!(pump(recv, uds_write), pump(uds_read, send));
    connection.close(0u32.into(), b"mcp session closed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Security review 2026-11-26 M7: one peer could start any number of
    /// processes.
    #[test]
    fn a_peer_holds_only_so_many_sessions() {
        let sessions = Sessions::default();
        let mut held: Vec<_> = (0..SESSIONS_PER_PEER)
            .map(|_| Place::take(&sessions, "alice").expect("room"))
            .collect();
        assert!(Place::take(&sessions, "alice").is_none());
        let bob = Place::take(&sessions, "bob").expect("another peer's own share");
        held.pop();
        held.push(Place::take(&sessions, "alice").expect("a place came free"));
        drop(bob);
        let others: Vec<_> = (0..SESSIONS)
            .filter_map(|n| Place::take(&sessions, &format!("p{n}")))
            .collect();
        assert_eq!(others.len(), SESSIONS - SESSIONS_PER_PEER);
        assert!(Place::take(&sessions, "carol").is_none(), "all peers together");
        drop((held, others));
        assert!(sessions.lock().unwrap().is_empty());
    }

    /// Security review 2026-11-26 M7: the command a peer drives inherited
    /// the daemon's tokens and API keys.
    #[tokio::test]
    async fn a_served_command_sees_no_credentials() {
        // Set by cargo for every test: something the daemon has and a
        // command has no need of.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let out = served_command("env").output().await.unwrap();
        let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
            .collect();
        assert!(names.iter().any(|name| name == "PATH"));
        // The shell adds PWD, SHLVL, _ and OLDPWD itself.
        let extra: Vec<_> = names
            .iter()
            .filter(|name| !idfon_config::passes_to_commands(name))
            .filter(|name| !["PWD", "OLDPWD", "SHLVL", "_", "__CF_USER_TEXT_ENCODING"].contains(&name.as_str()))
            .collect();
        assert!(extra.is_empty(), "{extra:?}");
    }
}

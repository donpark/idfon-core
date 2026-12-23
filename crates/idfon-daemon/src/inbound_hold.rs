//! `inbound.hold`: for a while, nothing that arrives is taken in.
//!
//! "Transfer to New iPhone" copies this daemon's state and then erases it. A
//! message taken after the copy was acknowledged to its sender and erased
//! with the old phone: gone on both sides. While held, whatever a remote
//! sends that would change the state (messages, contact requests, group and
//! contact changes, a device's sync batch) is refused as "try again", so a
//! sender keeps it in its outbox and delivers it to whichever phone comes
//! out of the transfer.
//!
//! Checked under the store lock, where the change would be made: once the
//! hold is answered, nothing is halfway in.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use idfon_protocol::{ErrorCode, Request, Response};

use crate::{error_response, not_saved, success, Store};

/// Data dirs that take nothing in now, each with how much it has refused.
///
/// Kept in memory only, so ending the process always lifts it, and not in
/// `Store`, so a daemon that starts again within its process (as the iPhone
/// app's does) is still held.
// carried-state: scope=process, ends=`inbound.hold` with `hold: false`, or process exit. The app lifts it
//   when a transfer fails or is cancelled; after one that finished, the next launch erases this data
static HELD: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

fn held() -> MutexGuard<'static, Option<HashMap<PathBuf, u64>>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `data_dir` takes nothing in now; counts what is refused for it.
/// Call it with the store locked, before the first change.
pub(crate) fn refuses(data_dir: &Path) -> bool {
    match held().as_mut().and_then(|held| held.get_mut(data_dir)) {
        Some(refused) => {
            *refused += 1;
            true
        }
        None => false,
    }
}

/// What a remote hears while held. `retryable`: a sender's outbox keeps a
/// message refused this way (`refused` in lib.rs).
pub(crate) const REFUSAL: &str = "not taking messages right now; try again later";

pub(crate) fn refusal(request: &Request) -> Response {
    error_response(
        request.id.clone(),
        &request.method,
        ErrorCode::Internal,
        REFUSAL.into(),
        true,
    )
}

/// `inbound.hold { hold }`: starts or ends it; asking again changes nothing.
/// Once `{ held: true }` is answered, all that was taken in before is saved
/// and nothing more is. Local IPC only: a remote reaches `message.receive`
/// and no other method.
pub(crate) fn inbound_hold(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(hold) = request.params.get("hold").and_then(serde_json::Value::as_bool) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "hold is required (true or false)".into(),
            false,
        );
    };
    let state = store.lock().expect("store mutex poisoned");
    let mut held = held();
    let held = held.get_or_insert_with(HashMap::new);
    if !hold {
        if let Some(refused) = held.remove(&state.data_dir) {
            tracing::info!(target: "idfon.daemon", refused, "taking messages again");
        }
        return success(request, serde_json::json!({"held": false}));
    }
    if let Err(error) = state.save_unsaved() {
        return not_saved(request, &error);
    }
    if !held.contains_key(&state.data_dir) {
        held.insert(state.data_dir.clone(), 0);
        tracing::info!(target: "idfon.daemon", "taking no messages until told otherwise");
    }
    success(request, serde_json::json!({"held": true}))
}

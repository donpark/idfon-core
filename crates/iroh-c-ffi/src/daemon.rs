//! Thin C-ABI wrapper over the `idfon-daemon` core. The thin `idfond`
//! binary (`crates/idfond`) links this dylib and calls [`idfon_daemon_run`],
//! which blocks until the daemon exits (ctrl_c or error). All daemon logic
//! lives in `crates/idfon-daemon`; this module only converts C arguments.

use std::ffi::CStr;
use std::os::raw::c_char;

pub const IDFON_DAEMON_OK: i32 = 0;
pub const IDFON_DAEMON_EARG: i32 = -1; // null or non-UTF-8 argument
pub const IDFON_DAEMON_EFAILED: i32 = -2; // daemon exited with an error (already printed to stderr)

/// Per-run relay selection parameter (docs/relay-config.md): wins over the
/// persisted configuration and `IDFON_RELAY_*` per field. Empty strings leave
/// a field unset (a lower source fills it). Call before `idfon_daemon_run`;
/// it applies to every endpoint this process binds.
///
/// # Safety
///
/// `urls` and `token` are NULL or NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn idfon_relay_settings_set(urls: *const c_char, token: *const c_char, only: bool) {
    let to_option = |pointer: *const c_char| -> Option<String> {
        if pointer.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(pointer) }
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    idfon_core::relay::set_parameter_override(idfon_core::relay::RelayConfig {
        urls: to_option(urls),
        token: to_option(token),
        only,
        ..Default::default()
    });
}

/// Per-run path policy parameter (docs/relay-config.md, "Path policy"):
/// `bulk` is `auto` | `direct-only` | `any`, `media` is `any` |
/// `direct-only`. NULL or an empty string leaves a field to the lower tiers;
/// an unknown word is logged and ignored. Independent of
/// [`idfon_relay_settings_set`]: neither call clears the other. Call before
/// binding endpoints.
///
/// # Safety
///
/// `bulk` and `media` are NULL or NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn idfon_relay_policy_set(bulk: *const c_char, media: *const c_char) {
    let word = |pointer: *const c_char| -> Option<String> {
        if pointer.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(pointer) }
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    use idfon_core::relay::{parse_policy, set_parameter_policy};
    set_parameter_policy(parse_policy("bulk", word(bulk)), parse_policy("media", word(media)));
}

/// Runs the daemon on the calling thread until it exits. `socket_path` and
/// `data_dir` must be non-null; `transport` may be NULL for the default
/// ("iroh"; the only other valid value is "fake"). Returns
/// `IDFON_DAEMON_OK` after a clean ctrl_c shutdown, or a negative code with
/// the error already printed to stderr.
///
/// # Safety
///
/// `socket_path`, `data_dir` and `transport` are NULL or NUL-terminated
/// strings.
#[no_mangle]
pub unsafe extern "C" fn idfon_daemon_run(
    socket_path: *const c_char,
    data_dir: *const c_char,
    transport: *const c_char,
) -> i32 {
    let to_option = |pointer: *const c_char| -> Option<String> {
        if pointer.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(pointer) }
            .to_str()
            .ok()
            .map(|value| value.to_owned())
    };
    let (Some(socket), Some(data_dir)) = (to_option(socket_path), to_option(data_dir)) else {
        return IDFON_DAEMON_EARG;
    };
    let config = idfon_daemon::DaemonConfig {
        socket: socket.into(),
        data_dir: data_dir.into(),
        transport: to_option(transport),
        idle_exit: None,
    };
    match idfon_daemon::run_blocking(config) {
        Ok(()) => IDFON_DAEMON_OK,
        Err(error) => {
            eprintln!("idfond: {error}");
            IDFON_DAEMON_EFAILED
        }
    }
}

/// Nothing to keep yet, or the profile could not be read or written. The
/// reason goes to stderr.
pub const IDFON_PROFILE_EFAILED: i32 = -2;

/// A copy of the profile in `data_dir` for the phone's own secret store:
/// identity keys, contacts, groups, grants and blocks, no messages
/// (`idfon_daemon::keep_profile`). JSON; its `name`, `account` (id) and
/// `contacts` (a count) are for asking whether to restore it, and `format` for
/// whether this build can (`idfon_profile_format`). It holds private keys:
/// never send it or write it to a file. Free it with
/// `idfon_client_result_free`. May run while the daemon does. Returns 0, or a
/// negative code.
///
/// # Safety
///
/// `data_dir` is NULL or a NUL-terminated string; `out` and `out_len` are
/// NULL or valid for one write each.
#[no_mangle]
pub unsafe extern "C" fn idfon_profile_keep(data_dir: *const c_char, out: *mut *mut u8, out_len: *mut usize) -> i32 {
    if data_dir.is_null() || out.is_null() || out_len.is_null() {
        return IDFON_DAEMON_EARG;
    }
    let Ok(data_dir) = unsafe { CStr::from_ptr(data_dir) }.to_str() else {
        return IDFON_DAEMON_EARG;
    };
    match idfon_daemon::keep_profile(data_dir.as_ref()) {
        Ok(copy) => {
            let boxed: Box<[u8]> = copy.into_boxed_slice();
            unsafe {
                *out_len = boxed.len();
                *out = Box::into_raw(boxed).cast();
            }
            0
        }
        Err(error) => {
            eprintln!("idfon profile copy: {error}");
            IDFON_PROFILE_EFAILED
        }
    }
}

/// The highest `format` of a copy this build reads. One above it is a later
/// build's: keep it, and ask for an update.
#[no_mangle]
pub extern "C" fn idfon_profile_format() -> u32 {
    idfon_daemon::KEPT_FORMAT
}

/// Puts a copy made by [`idfon_profile_keep`] into `data_dir`. Call it before
/// `idfon_daemon_run`, and only where there is no profile: one that is there
/// is never replaced. Whole or not at all. Returns 0, or a negative code.
///
/// # Safety
///
/// `data_dir` is NULL or a NUL-terminated string; `copy` is NULL or valid for
/// `copy_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn idfon_profile_restore(data_dir: *const c_char, copy: *const u8, copy_len: usize) -> i32 {
    if data_dir.is_null() || copy.is_null() {
        return IDFON_DAEMON_EARG;
    }
    let Ok(data_dir) = unsafe { CStr::from_ptr(data_dir) }.to_str() else {
        return IDFON_DAEMON_EARG;
    };
    let copy = unsafe { std::slice::from_raw_parts(copy, copy_len) };
    match idfon_daemon::restore_profile(data_dir.as_ref(), copy) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("idfon profile restore: {error}");
            IDFON_PROFILE_EFAILED
        }
    }
}

/// One request/response round-trip into the embedded feature set: the same
/// functions the daemon packaging serves over the RPC bridge
/// (`idfon_client_request`), called directly in-process — the embedder (the
/// iOS app) links this crate, so there is no socket and no separate
/// lifecycle. Result conventions mirror `idfon_client_request`: `IDFON_OK`
/// plus a heap buffer freed with `idfon_client_result_free`; `ok` (optional)
/// receives 1/0 for response.ok. `IDFON_ECONNECT` means the feature set has
/// not finished starting — retry, exactly like the bridge's connect error.
///
/// # Safety
///
/// `req` is valid for `req_len` bytes (NULL only when `req_len` is 0);
/// `out` and `out_len` are valid for one write each; `ok` is NULL or valid for
/// one write.
#[no_mangle]
pub unsafe extern "C" fn idfon_request(
    req: *const u8,
    req_len: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
    ok: *mut u8,
) -> i32 {
    use crate::client::{IDFON_EARG, IDFON_ECONNECT, IDFON_EINVALID, IDFON_EREQUEST, IDFON_ETOOLARGE, IDFON_OK};

    if out.is_null() || out_len.is_null() || (req.is_null() && req_len > 0) {
        return IDFON_EARG;
    }
    if req_len > idfon_protocol::MAX_FRAME_BYTES {
        return IDFON_EREQUEST;
    }
    let request = if req_len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(req, req_len) }
    };
    let (body, response_ok) = match idfon_daemon::request_json(request) {
        Ok(result) => result,
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => return IDFON_ECONNECT,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => return IDFON_ETOOLARGE,
        Err(_) => return IDFON_EINVALID,
    };
    if !ok.is_null() {
        unsafe { ok.write(u8::from(response_ok)) };
    }
    let boxed: Box<[u8]> = body.into_boxed_slice();
    unsafe {
        *out_len = boxed.len();
        *out = Box::into_raw(boxed).cast();
    }
    IDFON_OK
}

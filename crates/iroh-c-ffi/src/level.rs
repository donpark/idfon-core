//! The protocol level for the apps, which write call controls themselves
//! (docs/protocol.md "Protocol level").

use std::ffi::{c_char, CStr, CString};
use std::sync::LazyLock;

use idfon_protocol::level::{Behind, Levels};

/// The value of the `levels=` line on every call control this build starts a
/// call with. Lives as long as the process: never free it.
#[no_mangle]
pub extern "C" fn idfon_levels() -> *const c_char {
    // carried-state: scope=build, ends=process exit; this build's own levels, never written again
    static LINE: LazyLock<CString> =
        LazyLock::new(|| CString::new(Levels::ours().line()).expect("digits and a dash hold no NUL"));
    LINE.as_ptr()
}

/// Who has to update before a call with a build that said `levels` (a
/// control's `levels=` value) can work: 0 nobody, 1 this phone, 2 the other.
/// NULL or anything unreadable is 0.
///
/// # Safety
///
/// `levels` is NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn idfon_levels_behind(levels: *const c_char) -> i32 {
    if levels.is_null() {
        return 0;
    }
    let theirs = unsafe { CStr::from_ptr(levels) }.to_str().ok().and_then(Levels::read);
    match theirs.and_then(|theirs| Levels::ours().behind(theirs)) {
        None => 0,
        Some(Behind::Us) => 1,
        Some(Behind::Them) => 2,
    }
}

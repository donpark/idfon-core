//! Android start-up: what the core needs from the Java side before it runs.
//!
//! An Android process has no `/etc/resolv.conf` and no certificate store a
//! native library can read, so two dependencies ask the system through JNI:
//! iroh for the network's DNS servers, and rustls-platform-verifier for the
//! trust decision on a TLS certificate. Both panic when used before they were
//! given the app's `Context`.
//!
//! The certificate check also needs the class
//! `org.rustls.platformverifier.CertificateVerifier` in the app.

use std::{ffi::c_void, sync::Mutex};

use jni::{objects::JObject, JavaVM};
use safer_ffi::prelude::*;

/// Whether [`idfon_android_init`] has run.
// carried-state: scope=process, ends=never (the JVM and the Context are the process's own)
static READY: Mutex<bool> = Mutex::new(false);

/// Hand the core the process's JVM and its application `Context`. Call once
/// from the app's start-up, before any other entry of this library; a second
/// call does nothing. Returns 0, or 1 when the JVM refused.
///
/// # Safety
///
/// `vm` is this process's `JavaVM *`. `context` is a valid reference to an
/// `android.content.Context` in the calling thread, best the application's
/// (it is kept until the process ends).
#[ffi_export]
pub unsafe fn idfon_android_init(vm: *mut c_void, context: *mut c_void) -> i32 {
    if vm.is_null() || context.is_null() {
        return 1;
    }
    let mut ready = READY.lock().unwrap_or_else(|poison| poison.into_inner());
    if *ready {
        return 0;
    }
    let java = unsafe { JavaVM::from_raw(vm.cast()) };
    let done = java.attach_current_thread(|env| -> jni::errors::Result<()> {
        let context = unsafe { JObject::from_raw(env, context.cast()) };
        let kept = env.new_global_ref(&context)?;
        rustls_platform_verifier::android::init_with_env(env, context)?;
        unsafe { iroh::dns::install_android_jni_context(vm, kept.into_raw().cast()) };
        Ok(())
    });
    *ready = done.is_ok();
    i32::from(!*ready)
}

/// Holds the core still while Android counts the app among those nobody uses:
/// `idfon_daemon::rest`. Blocks for up to a second. 1 when it rests, 0 when
/// it had something to do. Any request, or a call that starts, ends it.
#[ffi_export]
pub fn idfon_android_rest() -> i32 {
    i32::from(idfon_daemon::rest::rest())
}

/// Ends a rest; harmless without one.
#[ffi_export]
pub fn idfon_android_wake() {
    idfon_daemon::rest::wake();
}

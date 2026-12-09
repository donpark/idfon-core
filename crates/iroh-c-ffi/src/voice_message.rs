//! Voice messages as Ogg Opus across the C ABI (`idfon_media::voice_message`):
//! the apps encode what they record before uploading it, and decode what
//! arrives before playing or transcribing it.
//!
//! Results follow `idfon_client_request`: `IDFON_OK` with a heap buffer the
//! caller frees with the matching `_free` function, or an error code with the
//! outputs set to NULL/0:
//! - `IDFON_EARG`: a NULL pointer, or a rate other than 8, 12, 16, 24 or 48 kHz
//! - `IDFON_ETOOLARGE`: longer than 30 minutes
//! - `IDFON_EINVALID`: not a valid Ogg Opus voice message (or a codec failure)

use std::panic::{catch_unwind, AssertUnwindSafe};

use idfon_media::voice_message::{self, VoiceMessageError};

// The values `client.rs` exports (that module is unix-only).
const IDFON_OK: i32 = 0;
const IDFON_EARG: i32 = -1;
const IDFON_ETOOLARGE: i32 = -6;
const IDFON_EINVALID: i32 = -7;

fn error_code(error: &VoiceMessageError) -> i32 {
    match error {
        VoiceMessageError::UnsupportedRate(_) => IDFON_EARG,
        VoiceMessageError::TooLong => IDFON_ETOOLARGE,
        VoiceMessageError::Invalid(_) | VoiceMessageError::Codec(_) => IDFON_EINVALID,
    }
}

/// Encodes `frames` samples of mono s16 PCM at `rate` Hz into an Ogg Opus
/// file, written to `*out`/`*out_len` (free with
/// `idfon_voice_message_free_bytes`).
///
/// # Safety
///
/// `pcm` is valid for `frames` reads (NULL only when `frames` is 0); `out`
/// and `out_len` are valid for one write each.
#[no_mangle]
pub unsafe extern "C" fn idfon_voice_message_encode(
    pcm: *const i16,
    frames: usize,
    rate: u32,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if out.is_null() || out_len.is_null() {
        return IDFON_EARG;
    }
    unsafe {
        *out = std::ptr::null_mut();
        *out_len = 0;
    }
    if pcm.is_null() && frames > 0 {
        return IDFON_EARG;
    }
    let samples = if frames == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(pcm, frames) }
    };
    let result = catch_unwind(AssertUnwindSafe(|| voice_message::encode(samples, rate)));
    match result {
        Ok(Ok(bytes)) => {
            let boxed = bytes.into_boxed_slice();
            unsafe {
                *out_len = boxed.len();
                *out = Box::into_raw(boxed).cast();
            }
            IDFON_OK
        }
        Ok(Err(error)) => error_code(&error),
        Err(_) => IDFON_EINVALID,
    }
}

/// Decodes an Ogg Opus voice message (`len` bytes, untrusted) into mono s16
/// PCM at `rate` Hz, written to `*out`/`*out_frames` (free with
/// `idfon_voice_message_free_pcm`).
///
/// # Safety
///
/// `ogg` is valid for `len` reads (NULL only when `len` is 0); `out` and
/// `out_frames` are valid for one write each.
#[no_mangle]
pub unsafe extern "C" fn idfon_voice_message_decode(
    ogg: *const u8,
    len: usize,
    rate: u32,
    out: *mut *mut i16,
    out_frames: *mut usize,
) -> i32 {
    if out.is_null() || out_frames.is_null() {
        return IDFON_EARG;
    }
    unsafe {
        *out = std::ptr::null_mut();
        *out_frames = 0;
    }
    if ogg.is_null() && len > 0 {
        return IDFON_EARG;
    }
    let bytes = if len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(ogg, len) }
    };
    let result = catch_unwind(AssertUnwindSafe(|| voice_message::decode(bytes, rate)));
    match result {
        Ok(Ok(samples)) => {
            let boxed = samples.into_boxed_slice();
            unsafe {
                *out_frames = boxed.len();
                *out = Box::into_raw(boxed).cast();
            }
            IDFON_OK
        }
        Ok(Err(error)) => error_code(&error),
        Err(_) => IDFON_EINVALID,
    }
}

/// Frees a file from `idfon_voice_message_encode`. NULL is a no-op.
///
/// # Safety
///
/// `ptr`/`len` are NULL/0 or a buffer and length this library returned and
/// has not freed.
#[no_mangle]
pub unsafe extern "C" fn idfon_voice_message_free_bytes(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    unsafe { drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len))) };
}

/// Frees samples from `idfon_voice_message_decode`. NULL is a no-op.
///
/// # Safety
///
/// `ptr`/`frames` are NULL/0 or samples and their count this library
/// returned and has not freed.
#[no_mangle]
pub unsafe extern "C" fn idfon_voice_message_free_pcm(ptr: *mut i16, frames: usize) {
    if ptr.is_null() || frames == 0 {
        return;
    }
    unsafe { drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, frames))) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_then_decode_through_the_c_abi() {
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| ((i as f64 * 0.05).sin() * 8_000.0) as i16)
            .collect();
        let (mut file, mut file_len) = (std::ptr::null_mut(), 0usize);
        let rc = unsafe { idfon_voice_message_encode(pcm.as_ptr(), pcm.len(), 16_000, &mut file, &mut file_len) };
        assert_eq!(rc, IDFON_OK);
        assert!(!file.is_null() && file_len > 0);
        let (mut samples, mut frames) = (std::ptr::null_mut(), 0usize);
        let rc = unsafe { idfon_voice_message_decode(file, file_len, 16_000, &mut samples, &mut frames) };
        assert_eq!(rc, IDFON_OK);
        assert_eq!(frames, pcm.len());
        unsafe {
            idfon_voice_message_free_pcm(samples, frames);
            idfon_voice_message_free_bytes(file, file_len);
        }
    }

    #[test]
    fn bad_input_gets_an_error_and_null_outputs() {
        let (mut samples, mut frames) = (std::ptr::dangling_mut::<i16>(), 7usize);
        let junk = b"OggS not really";
        let rc = unsafe { idfon_voice_message_decode(junk.as_ptr(), junk.len(), 16_000, &mut samples, &mut frames) };
        assert_eq!(rc, IDFON_EINVALID);
        assert!(samples.is_null());
        assert_eq!(frames, 0);
        let rc = unsafe { idfon_voice_message_decode(junk.as_ptr(), junk.len(), 44_100, &mut samples, &mut frames) };
        assert_eq!(rc, IDFON_EARG);
        let rc = unsafe { idfon_voice_message_decode(std::ptr::null(), 4, 16_000, &mut samples, &mut frames) };
        assert_eq!(rc, IDFON_EARG);
        let (mut file, mut file_len) = (std::ptr::null_mut(), 0usize);
        let rc = unsafe { idfon_voice_message_encode(std::ptr::null(), 0, 16_000, &mut file, &mut file_len) };
        assert_eq!(rc, IDFON_OK, "an empty message is still a file");
        unsafe { idfon_voice_message_free_bytes(file, file_len) };
    }
}

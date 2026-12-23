//! What each end says of its camera (idfon-home `docs/group-video-tiles.md`
//! §5.3).
//!
//! A viewer used to guess "camera off" from 2 s without frames, and a group
//! call must know whose camera is on before it watches anyone. Each end
//! publishes `{"camera": "on" | "off" | "paused"}` on a latest-value track
//! ([`TRACK`]) in its call broadcast, which only the call's members may read
//! (`CallState::audience`), and writes it when the camera switch changes
//! (`media_live_set_video_enabled`, hold) and again every [`REPEAT`], so a
//! reader that joins late has it soon. Each end reads the track from the
//! broadcasts it subscribes to and keeps the last value per leg
//! (`LegLink::camera`), for `media_live_member_video`. `paused` is a camera
//! that is on with no video going out: the upload guard holds it back, or its
//! encoders failed and are not up again yet (`crate::video_rate`).
//!
//! The value comes from a peer, so it is checked on the way in ([`clean`]):
//! at most [`MAX_BYTES`] before parsing, and only the three words; anything
//! else reads as unknown, which a viewer treats as off (no watch).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The latest-value track name in each call broadcast.
pub(crate) const TRACK: &str = "camera";
/// The track's delivery priority: after audio (80) and the viewer reports
/// (70), ahead of marks (65) and video (60). A few bytes now and then.
const PRIORITY: i8 = 67;
/// A value's bytes, refused before parsing: `{"camera":"paused"}` is 19.
pub(crate) const MAX_BYTES: usize = 64;
/// How often the publisher looks for a change.
const PERIOD: Duration = Duration::from_millis(250);
/// How often an unchanged value goes out again, for late readers.
const REPEAT: Duration = Duration::from_secs(2);
/// After a failed read, the wait before the track opens again; it doubles
/// with each failure in a row, up to [`REOPEN_MAX`].
const REOPEN_AFTER: Duration = Duration::from_millis(500);
const REOPEN_MAX: Duration = Duration::from_secs(8);
/// How long the last word holds while a new read of the track waits for its
/// first one: the publisher repeats it every [`REPEAT`].
const FIRST_WORD: Duration = Duration::from_secs(4);

/// What an end says of its camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Camera {
    On,
    Off,
    /// On, but the sender holds its video back (its upload guard,
    /// docs/group-video-tiles.md §7.2).
    Paused,
}

impl Camera {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Camera::On => "on",
            Camera::Off => "off",
            Camera::Paused => "paused",
        }
    }
}

/// The track's value on the wire. The field is free text so that a value
/// naming another word still parses (and reads as unknown) rather than
/// failing the read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Value {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
}

/// The camera a peer's value names, if it names one of the three words.
pub(crate) fn clean(value: &Value) -> Option<Camera> {
    match value.camera.as_deref()? {
        "on" => Some(Camera::On),
        "off" => Some(Camera::Off),
        "paused" => Some(Camera::Paused),
        _ => None,
    }
}

/// What one leg's peer last said of its camera.
#[derive(Debug, Default)]
pub(crate) struct Heard(Mutex<Option<Camera>>);

impl Heard {
    /// The peer's camera, if it said one of the three words on the track
    /// as it reads now (a peer that publishes no such track, or something
    /// else, says nothing). A reader keeps only the latest value, and an
    /// unchanged one does not arrive again, so the word is not timed out:
    /// it goes when the track ends or fails, or the leg does.
    ///
    /// WARNING: Regression Zone. A 6 s timeout here (2026-12-19) turned
    /// every member `off` a few seconds into the call, and no unit test saw
    /// it. Check: idfon-sdk `scripts/group-video-e2e.sh`.
    pub(crate) fn get(&self) -> Option<Camera> {
        *lock(&self.0)
    }

    fn set(&self, camera: Option<Camera>) {
        *lock(&self.0) = camera;
    }

    /// Forget the last word: the track went.
    fn clear(&self) {
        *lock(&self.0) = None;
    }
}

/// Create the camera track on a call broadcast being published: at
/// [`PRIORITY`], each update a group of its own, so a reader that joins
/// late gets the next value whole (as `crate::forward::create_track`).
pub(crate) fn create_track(
    broadcast: &iroh_live::moq_net::broadcast::Producer,
) -> Result<iroh_live::ValueWriter<Value>, iroh_live::ValueError> {
    let opts = iroh_live::ValueOpts::default()
        .with_priority(PRIORITY)
        .with_deltas(false);
    iroh_live::ValueWriter::with_opts(broadcast, TRACK, opts)
}

/// Publish call `call`'s camera whenever it changes, and every [`REPEAT`],
/// until the call or the writer goes.
pub(crate) fn spawn_publisher(call: u64, writer: iroh_live::ValueWriter<Value>) -> tokio::task::JoinHandle<()> {
    crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut interval = tokio::time::interval(PERIOD);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last: Option<(Camera, Instant)> = None;
        loop {
            interval.tick().await;
            let Some(call) = crate::media::lookup(call) else {
                return;
            };
            let camera = call.camera_state();
            let now = Instant::now();
            if last.is_some_and(|(said, at)| said == camera && now.saturating_duration_since(at) < REPEAT) {
                continue;
            }
            let value = Value {
                camera: Some(camera.as_str().to_owned()),
            };
            if let Err(error) = writer.update(&value) {
                tracing::info!(target: "quality", call = call.id, %error, "camera state: not published, stopping");
                return;
            }
            if last.is_none_or(|(said, _)| said != camera) {
                tracing::info!(target: "idfon.media", call = call.id, camera = camera.as_str(), "camera state");
            }
            last = Some((camera, now));
        }
    })
}

/// Read what `link`'s peer says of its camera from the broadcast that serves
/// `subscription`, into `link`, until the subscription ends; the reader stops
/// when the returned guard drops. A failed read or an ended track opens the
/// track again, less and less often (as `crate::forward::spawn_reader`).
///
/// WARNING: Regression Zone. A new read never starts by forgetting the last
/// word. A leg subscribes again every 30 s that its talker is silent (the
/// pause backstop, crate::media), and forgetting it there read a quiet member
/// as `off` until the new track spoke, which took their picture off the
/// screen (2026-12-21). It goes when the track fails, or when a new one says
/// nothing for [`FIRST_WORD`]. Check: `a_silent_member_keeps_their_picture`.
pub(crate) fn spawn_reader(
    call: u64,
    link: std::sync::Arc<crate::media::LegLink>,
    subscription: &iroh_live::Subscription,
) -> Reader {
    let subscription = subscription.clone();
    Reader(crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut failures = 0u32;
        loop {
            let error = match open(&subscription) {
                Ok(mut reader) => {
                    let mut said = false;
                    loop {
                        let latest = reader.latest();
                        tokio::pin!(latest);
                        let value = if said {
                            latest.await
                        } else {
                            tokio::select! {
                                value = &mut latest => value,
                                () = tokio::time::sleep(FIRST_WORD) => {
                                    link.camera.clear();
                                    latest.await
                                }
                            }
                        };
                        said = true;
                        match value {
                            Ok(Some(value)) => {
                                failures = 0;
                                link.camera.set(clean(&value.value));
                            }
                            Ok(None) => break "the track ended".to_string(),
                            Err(error) => break error.to_string(),
                        }
                    }
                }
                Err(error) => error.to_string(),
            };
            // A member who vanished, or whose track broke, says nothing now.
            link.camera.clear();
            failures += 1;
            if failures == 1 {
                tracing::info!(target: "quality", call, %error, "camera state: track lost, opening again");
            }
            tokio::select! {
                () = subscription.closed() => return,
                () = tokio::time::sleep(reopen_wait(failures)) => {}
            }
        }
    }))
}

/// Track [`TRACK`] of the broadcast that serves `subscription` now, read at
/// [`PRIORITY`], refusing a value over [`MAX_BYTES`].
fn open(
    subscription: &iroh_live::Subscription,
) -> Result<iroh_live::json::snapshot::Consumer<Value>, iroh_live::moq_net::Error> {
    let track = subscription.broadcast().track(TRACK)?;
    Ok(iroh_live::json::snapshot::Consumer::new(track, read_config()))
}

/// The reader's settings: a value over [`MAX_BYTES`] is refused before it
/// is parsed (the Security invariant in AGENTS.md).
fn read_config() -> iroh_live::json::snapshot::consumer::Config {
    let mut config = iroh_live::json::snapshot::consumer::Config::default();
    config.priority = PRIORITY;
    config.max_size = Some(MAX_BYTES);
    config
}

fn reopen_wait(failures: u32) -> Duration {
    REOPEN_AFTER
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(REOPEN_MAX)
}

/// A running camera-state reader; dropping it stops the reader.
pub(crate) struct Reader(tokio::task::JoinHandle<()>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<Camera> {
        serde_json::from_str::<Value>(text).ok().as_ref().and_then(clean)
    }

    /// Security invariant: a peer's camera state is one of three words,
    /// bounded before parsing. Anything else reads as unknown (no watch).
    #[test]
    fn a_peers_camera_state_is_one_of_three_words() {
        assert_eq!(parse(r#"{"camera":"on"}"#), Some(Camera::On));
        assert_eq!(parse(r#"{"camera":"off"}"#), Some(Camera::Off));
        assert_eq!(parse(r#"{"camera":"paused"}"#), Some(Camera::Paused));
        for junk in [
            r#"{"camera":"ON"}"#,
            r#"{"camera":"on "}"#,
            r#"{"camera":"relayed"}"#,
            r#"{"camera":""}"#,
            r#"{"camera":1}"#,
            r#"{"camera":null}"#,
            r#"{}"#,
            r#"{"other":"on"}"#,
            r#"[]"#,
            "not json",
        ] {
            assert_eq!(parse(junk), None, "{junk}");
        }
        // The longest value the publisher writes fits the read bound, which
        // keeps anything a peer could pad well under a frame.
        let longest = serde_json::to_string(&Value {
            camera: Some("paused".into()),
        })
        .unwrap();
        assert!(longest.len() <= MAX_BYTES, "{longest}");
        let heard = Heard::default();
        assert_eq!(heard.get(), None, "nothing said yet");
        heard.set(None);
        assert_eq!(heard.get(), None, "junk says nothing");
        heard.set(Some(Camera::On));
        assert_eq!(heard.get(), Some(Camera::On));
    }

    #[test]
    fn a_word_holds_until_the_track_goes() {
        let heard = Heard::default();
        assert_eq!(heard.get(), None);
        heard.set(Some(Camera::On));
        assert_eq!(heard.get(), Some(Camera::On), "an unchanged word does not arrive again");
        heard.clear();
        assert_eq!(heard.get(), None, "the track ended");
    }

    #[test]
    fn the_reader_refuses_a_value_past_the_bound() {
        assert_eq!(read_config().max_size, Some(MAX_BYTES));
    }

    /// Any value a peer can publish (crates/idfon-stress).
    #[test]
    fn any_camera_value() {
        idfon_stress::text(
            "camera words",
            &[r#"{"camera":"on"}"#, r#"{"camera":"paused"}"#],
            |text| {
                parse(text);
            },
        );
    }
}

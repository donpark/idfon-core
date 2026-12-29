# iroh `C` FFI

The C ABI over the idfon core that the apps link (`libiroh_c_ffi.dylib` /
`.a` on Apple, `.so` on Android): daemon, IPC client, media and voice.

## Headers

There is no generated header. Each app declares the functions it calls in its
own C header, so a changed or removed export must change there too.

## Android (`src/android.rs`)

```c
int32_t idfon_android_init(void *vm, void *context); // 0, or 1: refused
```

Call it once, before anything else, with the `JavaVM *` and the application
`Context`: DNS servers and TLS trust come from the system through JNI. The app
must contain the class `org.rustls.platformverifier.CertificateVerifier`. Set
`HOME` (or `IDFON_HOME`) and `TMPDIR` to the app's own directories first; the
process has no usable defaults. [`docs/build.md`](../../docs/build.md) has the
build command.

## Calls (`src/media.rs`, `src/video.rs`)

One process holds any number of calls at once (multi-call plan, step 2). A
call's media is a handle:

```c
uint64_t media_call_open(char const *call_id); // never 0
void     media_call_close(uint64_t call);       // idempotent
uint8_t  media_call_set_focus(uint64_t call, uint8_t focused);
```

A handle is a `uint64_t` looked up in a registry, not a pointer (the plan's
`*MediaCall`): a stale handle (closed, or never opened; 0 is never a call) is
a harmless error on every entry, never a use-after-free. `call_id` is the
app's call id, used only in traces.

**Lifecycle.** Open a handle per call (ringing or dialing), pass it to every
per-call entry, close it when the call ends. Closing stops the call's
publication, listen legs and incoming video. A new handle starts focused, mic
on, camera off, with no network. The media plane (endpoint, node, accept side;
on iOS the side-channel mounts on the in-process daemon's identity endpoint)
is shared by every call: the first publication, leg or video watch builds it
and the last one to end shuts it down, so every publishing call returns the
same `media_live_endpoint_addr`.

**Focus (hold).** `media_call_set_focus(call, 0)` holds the call: it keeps its
publication and its legs, sends silence and no video (as a mute and
camera-off do, so the far side's stall watchdog sees a mute), and its legs
are silent in the mix (`media_live_member_levels` reports 0 for them). The
mic and camera pushes reach only focused calls whose send switch is on, and a
held or muted call's silence is not counted as a capture underrun. Hold
silences the `push` source; the `mic` and `file:` sources (tests, tools) are
not gated. Several calls may be focused at once; at most one is the apps'
policy. A held call's incoming video keeps running until the app stops it.

**Per call** (`call` first):

```c
char *  media_live_start_with_profile(uint64_t call, uint8_t audio, uint8_t video,
                                      char const *source, char const *codec,
                                      uint32_t sample_rate, uint32_t channels);
void    media_live_stop(uint64_t call);
uint8_t media_live_state(uint64_t call);
uint8_t media_call_quality(uint64_t call);
char *  media_live_last_error(uint64_t call);
char *  media_live_endpoint_addr(uint64_t call);
uint8_t media_live_subscribe_with_addrs(uint64_t call, char const *ticket, char const *addrs);
uint8_t media_live_preconnect(uint64_t call, char const *ticket, char const *addrs);
uint8_t media_live_admit(uint64_t call, char const *peer);
void    media_live_unsubscribe(uint64_t call);
uint8_t media_live_add_member(uint64_t call, char const *ticket, char const *addrs);
uint8_t media_live_remove_member(uint64_t call, char const *peer);
char *  media_live_member_levels(uint64_t call);
float   media_live_speech_level(uint64_t call);
uint8_t media_live_set_audio_enabled(uint64_t call, uint8_t enabled);
uint8_t media_live_set_video_enabled(uint64_t call, uint8_t enabled);
char *  media_live_summary(uint64_t call);
uint8_t media_live_set_audio_preference(uint64_t call, char const *codec);
// Offer a second codec beside the chosen one, which a listener can move to
// (on for a new call; 0: the chosen codec only, for music and one voice
// quality throughout). Before the start, or before media_live_switch_audio.
uint8_t media_live_set_audio_alternate(uint64_t call, uint8_t on);
// Change what a live call's mic sends in place: the picture, ticket, audience
// and mute stay, nobody is invited again. fec as media_audio_set_fec. Push
// nothing while it runs, then push the new rate and channels. 0, or 1 (the old
// audio goes on; media_live_last_error says why).
uint8_t media_live_switch_audio(uint64_t call, char const *codec, uint32_t sample_rate, uint32_t channels, uint8_t fec);
char *  media_video_start(uint64_t call, char const *ticket);
void    media_video_stop(uint64_t call);
char *  media_video_last_error(uint64_t call);
uint8_t media_video_set_render_cb(uint64_t call, void const *ctx,
                                  void (*cb)(void const *, uint8_t const *, size_t,
                                             uint32_t, uint32_t, uint64_t));
void    media_video_clear_render_cb(uint64_t call);
uint8_t media_video_set_start(uint64_t call, char const *start);
char *  media_video_settled_start(uint64_t call);
```

- `media_video_settled_start` is where the call's video settled: the rung
  their video held 10 s without a drop, and the rate ours went out at over
  its last minute (empty if neither). It is opaque: read it before
  `media_call_close`, keep it per contact and network as it is, and pass it
  to the next call's `media_video_set_start` before `media_video_start` and
  `media_live_start`. The rung picks where their video starts in a group
  call (`idfon-adapt/src/video_rung.rs`); a 1:1 call always opens the top
  rung (`slide_down.rs`). Our rate starts a fifth under the kept one, but
  between 450 kbps and 1 Mbps (`video_rate.rs`, `start_from`).

- `media_call_quality` is what a 1:1 call's screen says about it: 0 nothing,
  1 "Poor connection", 2 "Video improving…". Poll it with `media_live_state`,
  whose troubles come first (`idfon-adapt/src/call_quality.rs`,
  `docs/media-adaptation.md` item 35).
- `media_live_subscribe_with_addrs` is the 1:1 entry: its leg replaces this
  call's legs. Other calls keep theirs.
- `media_live_preconnect` is the ringing callee's warm-up: it dials the
  caller's media endpoint without subscribing, so the connection has the ring
  to find a direct path. The call holds the session until it closes.
- `media_live_admit` lets a peer read this call's publication before the call
  listens to it. Admit only the sender of the answer to the call you are
  dialing (`action=answered`); everyone else waits for a listen leg.
- `media_live_unsubscribe` stops this call's legs and clears its audio
  preference. Set the preference again before a new subscribe.
- For a stale handle: a returned string is empty, a returned `uint8_t` is 1
  (`media_live_state` is 0, idle; `media_call_quality` is 0, nothing to say;
  `media_live_member_levels` is `{}`, `media_live_speech_level` is 0), and
  `media_live_last_error` / `media_video_last_error` say "unknown media call
  handle".

**Process-wide** (no handle): `media_audio_push_samples`,
`media_audio_push_frames`, `media_video_push_frame` (BGRA) and
`media_video_push_yuv` (4:2:0 planes, for Android's cameras; the devices: they fan
out to every focused call whose send switch is on and, for audio, whose
publisher's channel count matches), `media_audio_set_playback_cb` (one shell
output; every call's legs mix into it), `media_audio_set_volume`,
`media_audio_set_bitrate`, `media_audio_set_fec` (rebuilds the calls whose
Opus encoding it changes; back to automatic when the last call closes),
`media_audio_probe`, `media_audio_input_count`,
`media_audio_output_count`, `media_live_path_changed`, `media_live_reconnect`
(kicks every call's legs), `media_emergency_stop` (stops every call's media;
the handles stay valid and empty), `media_liquid_*`, and the `media_health_*`
functions.

**Audience.** Each call's publication has a random broadcast name and is
visible only to the call's own members: its audience is the set of peers its
legs listen to (`Audience::Peers`, kept in sync as legs come and go), never an
app-set list. So a member of call A cannot subscribe to call B (test
`only_call_members_can_subscribe_to_the_call`).

**Health and ABR stay process-wide** for now. One health attachment and
record follow the newest call (the highest handle) whose leg attached: an
older call's leg cannot take them back, and only that call's
`media_live_stop` (or close) folds the record. One audio ABR driver follows
the call that last published (or rebuilt its audio), over the sessions of
that call's members only. `media_live_summary(call)` reports the call's own
codecs and incoming video and the shared health attachment's path. Per-call
health is a follow-up.

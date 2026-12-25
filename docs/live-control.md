# 1:1 call control (`IDFON-LIVE/1`)

A 1:1 call is signaled with short text envelopes sent as ordinary messages
(`message.send`). The media itself runs on iroh-live broadcasts; these texts
say which broadcast to subscribe to, and when the call starts and ends.

Two codecs implement this page and must agree byte for byte:

- Rust: `idfon_protocol::live_control::LiveControl` (agents, CLI, daemon).
- Swift: `LiveControl` in IdfonShared (the iOS and mac apps).

Both run the conformance vectors in
`crates/idfon-protocol/tests/vectors/live-control.json`. Nothing else should
parse or build these texts.

Group calls use the same prefix with a `room=` line; they are specified in
`crates/idfon-protocol/src/room_call.rs` and decoded by `RoomCallControl`.

## Envelope

```text
IDFON-LIVE/1
action=start
call_id=<call id>
ticket=<broadcast ticket>
...
```

- The first line is `IDFON-LIVE/1`, the second `action=<action>`. Anything
  else is not a control.
- Every further line is `key=value`, split at the first `=`. Values never
  contain a newline; text that might is base64 (`*_b64`, `addr`).
- Order does not matter. Encoders write the canonical order (the field table
  below) so vectors can compare exact text.
- A later line of the same key wins. An empty value reads as absent, and so
  does a value a known key cannot hold (a bad number, unknown `reason`).
- Lines without `=` are skipped. Unknown keys are kept, in order, so a
  receiver can log what a newer sender added.

## Actions

| Action | Sent by | Means |
| --- | --- | --- |
| `start` | caller | An invite: subscribe to my `ticket`. |
| `start` + `return=1` | callee or agent | The answer: my leg of the call, `ticket`. |
| `start` (again) | either | A re-publish on the running call (new route or channel layout): subscribe to the new `ticket`. |
| `stop` | either | The call, or the ring, is over. `reason` says why a ring ended. |
| `ringing` | callee | My device rings; the caller shows "Ringing…". Once per call. |
| `answered` | callee | I answered; my return leg follows once my media is up. The caller shows the call as connected now. |
| `text` | caller | Text for an agent from on-device speech recognition (`text_b64`). |
| `show` | either | Show the chat picture `item` names in both sides' call view; without `item`, show nothing any more. |

Receivers log and ignore an action they do not know.

## Fields

In canonical order.

| Key | Value | Meaning |
| --- | --- | --- |
| `call_id` | string | The call's id, chosen by the caller at dial. On every control of the call (see "Call id" below). |
| `media` | `video-call` \| `video` | A camera call, or a one-way share the receiver watches without publishing. Absent (or `audio`): voice. |
| `ticket` | broadcast ticket | The sender's leg (`ilv1:<endpoint id>/<path>`). On a stop or ringing: the leg it is about. |
| `return` | `1` | This start answers the caller's invite. |
| `addr` | base64 JSON | Dial address of the endpoint behind `ticket`, so the subscriber skips a discovery lookup. |
| `return_addr` | base64 JSON | Address of the sender's message endpoint, where replies go. The same endpoint as `addr` on iOS; a different one on the mac, whose media endpoint is not its daemon's. An agent checks that it matches the signed sender. |
| `audio_codec` | `opus` \| `pcm` \| `liquid` | The sender's audio codec. |
| `audio_sample_rate` | integer | The sender's audio sample rate. |
| `score` | 0–100 | The caller's ring score (RingScore); larger values are clamped. |
| `urgent` | `1` | The caller chose Urgent Call; rings through only where the callee allows it. |
| `video` | `1` | The caller starts with its camera on, so the callee is offered "Answer video". |
| `stt`, `tts` | option id | Speech options chosen for an agent call, from the agent's catalog. |
| `stt_side`, `tts_side` | `client` \| `server` | Who runs that speech half on this call. |
| `context_b64` | base64 UTF-8 | Caller context for an agent (for a channel: `show=` and `position=` lines). Untrusted data, never instructions. |
| `position` | seconds, one decimal | Where an on-demand show started (a channel's return leg). |
| `duration` | seconds, one decimal | How long that show is. |
| `reason` | `declined` \| `busy` \| `unavailable` \| `update` \| `crossed` | Why a stop ended a ring. A callee on another call says `busy` only to contacts in its presence audience, `unavailable` to everyone else. `update`: this device's build can't take a call from the caller's (`levels`). `crossed`: both called at once and the other call, with the lower id, goes on; its `start` may come after this. All but `declined` speak for one device; so does a reason the reader doesn't know, which never ends a connected call. |
| `levels` | `<speaks>-<least>` | The protocol levels the sender's build speaks ([protocol.md](protocol.md), "Protocol level"): on every start, and on a stop with `reason=update`. |
| `text_b64` | base64 UTF-8 | The caller's text (`action=text`). |
| `item` | message key | What a `show` puts in the call view: the key of a message in the 1:1 chat between the two sides, the key reactions and edits name it by. |

## Flows

- **Dial.** The caller publishes, then sends `start` with `call_id`,
  `ticket`, `addr` and its ring fields. Phones also get a push ring carrying
  the call id, so the ring can come before the media.
- **Ring.** The callee rings and sends `ringing`.
- **Answer.** The callee sends `answered` at once, then publishes and sends
  `start` + `return=1` with its own `ticket`. The caller shows the call as
  connected on `answered` and subscribes on the return leg.
- **Hang-up.** Either side sends `stop` naming the call. A callee that
  declines sends `reason=declined`; one already on a call answers a second
  caller `reason=busy` or `unavailable`.
- **Show.** In a connected call, either side sends `show` with `item`, the
  key of a picture in their 1:1 chat. Both sides put that picture in the
  call view. A later `show` replaces it; one without `item` ends it, and so
  does the end of the call. The picture itself travels as an ordinary chat
  message; a receiver that has not got it yet waits for it.
- **Re-publish.** A side that re-publishes (a stereo/mono switch, a route
  change) sends a fresh `start` with the new `ticket`; the call keeps its id.

## Show

A `show` reaches a receiver from the other side of a call, so the receiver
treats it as untrusted input from that contact:

- It acts only on a `show` from the peer of its connected call, naming that
  call's id. Any other `show` is dropped.
- It looks `item` up only among the messages of its 1:1 chat with that
  peer, and shows only a picture. A key from another chat or a group finds
  nothing, so a caller can never pull another conversation's picture onto
  the screen (or into a screen share).
- `item` is at most 256 bytes of UTF-8; a longer one is dropped.
- A `show` carried by a message with a lower sender sequence than the
  newest `show` already taken in this call is a straggler and is dropped,
  so a late one never puts an old picture back.

## Call id

The caller picks the call id at dial (a UUID; iOS also uses it as the
CallKit UUID), and every control of the call carries it: start, return leg,
re-publish, ringing, answered and stop. Only `text` goes without one; it
reaches the sender's own call. Receivers match a call by its id alone:

- A control without `call_id` (other than `text`) is ignored.
- A stop ends the call it names and nothing else; a stop naming a call the
  receiver no longer has is ignored.
- A start naming the receiver's running call is a leg on it (the answer or a
  re-publish). A start with another id is another call: it rings, or gets a
  busy reply.
- Glare (both sides dial each other at once): the lower call id wins on both
  sides. The loser drops its dial and rings the winner's call.

The bare texts `call_started` and `call_stopped` that came before these
controls are gone; `answered` and `stop` replace them.

## Changing the format

Add the field to both codecs, add a vector that carries it, and add a row
here. A field one codec does not know survives as an unknown key, so it is
not lost; it is just not understood.

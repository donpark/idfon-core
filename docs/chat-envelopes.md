# Chat envelopes

The small messages the apps exchange around a conversation: typing, read
receipts, reactions, edits, unsends, link previews, presence, profile photos
and their checks, doorbell keys, "free to talk?" knocks, cards, group
invites, mentions, introduction notices and sharing preferences. Each one
is a whole message by itself (never mixed with text), except a mention and a
link preview, which ride after the text they belong to. They are
sent with `message.send`, or `room.send` in a group. They are `IDFON-*/1` text envelopes like the others (`reply-blocks.md`):
a first line naming the envelope, then `key=value` lines. A client that does not
know one shows it as text, so an app that sends them must also read them.

## Naming a message

Reactions, edits, unsends and receipts point at an earlier message by its **key**: the
sender's `idempotency_key` up to the first `:`. The receiver finds it in the
`message.received` event (`data.idempotency_key`); the sender knows it because it
chose it. `message_id` can't be used for this: a room send creates one message
per member, each with its own id, while all of them carry the same base key
(`<key>:<member>`).

A key names a message within its conversation and author. Clients make keys
unique (the apps use a random UUID: `ios-<uuid>`, `mac-<uuid>`).

## Envelopes

### Typing — `IDFON-TYPING/1`

```
IDFON-TYPING/1
state=on
```

`state=on` while the person is writing (sent at most every few seconds), `off`
when they stop or clear the composer. Not stored, not durable, no retries. The
receiver shows "typing…" until `off`, a message from them arrives, or about
6 seconds pass. It ignores one that is more than 10 seconds old when it arrives.

### Read receipt — `IDFON-READ/1`

```
IDFON-READ/1
ref=<key>
```

"I have seen your messages up to and including `ref`." Sent in 1:1 chats only,
when the chat is on screen and its latest message from the other person
changes. The receiver marks that message and every earlier one it sent in the
chat as read. Read receipts are a person's choice: the apps have a setting to
stop sending them.

### Reaction — `IDFON-REACT/1`

```
IDFON-REACT/1
ref=<key>
emoji=👍
```

One reaction per person per message: a new one replaces theirs, and an empty
`emoji=` removes it. Durable (outbox).

### Edit — `IDFON-EDIT/1`

```
IDFON-EDIT/1
ref=<key>
text=<base64 of the new UTF-8 text>
```

Replaces the text of the sender's own earlier message (base64 so the new text
can never look like an envelope). The receiver applies it only when the
referenced message's author is the envelope's sender, and marks the message
"Edited". Durable (outbox).

### Unsend — `IDFON-UNSEND/1`

```
IDFON-UNSEND/1
ref=<key>
```

Takes back the sender's own earlier message ("Undo Send"; the iPhone app
offers it for two minutes after sending). The receiver applies it only when
the referenced message's author is the envelope's sender: the message's
content and reactions go, and a line ("Sam unsent a message") takes its
place, which never counts as unread. The sender withdraws any sends of the
message still queued before sending this. A receiver that already read or
saved the message keeps what it read: unsend is a courtesy, not a recall.
Durable (outbox).

### Presence — `IDFON-PRESENCE/1`

```
IDFON-PRESENCE/1
state=online
```

"Online" (never "last seen"). An app sends `online` when it comes to the
front and every couple of minutes while it stays there, and `offline` when it
leaves. It sends only to the contacts allowed to see it
(`visibility.audience { aspect: "presence" }`, see `identity.md`; no one until
the person turns "Online" on), with one
attempt and never queued. Someone the last `online` didn't reach is left out
for longer and longer, up to ten minutes, until something comes from them, the
network changes or the app is opened again. The receiver shows someone as online for a few
minutes after their last `online`, or after any message from them. A
contact who just came online may get an `online` back, so both see each other.

### Moved device — `IDFON-DEVICES/1`

```
IDFON-DEVICES/1
```

Sent by the daemon, never by an app: the sender's devices changed (a new
phone after Transfer to New iPhone). The envelope's signed `device_set` is
the news, so the body is just the name. The receiving daemon takes the set
in (`docs/multi-device.md` §5) and drops the message, so apps never see it.
Durable, once per set, to every contact holding a set (not to agent
holders, which drop it anyway).

### Profile photo — `IDFON-PROFILE/1`

```
IDFON-PROFILE/1
photo=<base64 of a small square JPEG>
```

Your photo, sent only to answer a check (`IDFON-PROFILE-CHECK/1`, below)
from a contact whose copy is out of date. An empty `photo=` removes it. Sent at
once, while both are up; not durable (never queued in the outbox).

### Profile photo check — `IDFON-PROFILE-CHECK/1`

```
IDFON-PROFILE-CHECK/1
have=<version of the copy held, or empty for none>
```

Photos are pulled, not pushed. An app asks a contact for their photo only
when both are known to be up: a message from them just arrived, one to them
was just delivered, or a call with them just connected. It asks at most once
an hour per contact, and only people (not agents, not people known only
through a group). `have` is the version of the copy it holds: the first 8
bytes of the JPEG's SHA-256, in lowercase hex; any other value is refused.

The owner answers only when that copy is out of date:

- The asker may see the photo (`visibility.audience { aspect: "photo" }`)
  and there is one: the photo, unless `have` is already its version.
- Otherwise (the asker may not see it, or there is no photo): an empty
  photo if `have` names a copy, else nothing.

So a new photo reaches a contact the next time they are in touch, a contact
who loses sight of it is told at their next check, and nothing waits in an
outbox. A deleted contact's photo is dropped; adding them again checks at
once. Checks in the launch replay or older than two minutes are not
answered. Not durable. Agents drop both envelopes.

### Doorbell key — `IDFON-DOORBELL/2`

```
IDFON-DOORBELL/2
key=<base64 of a 1216-byte X-Wing public key>
issued_at=<Unix seconds>        (optional; when this key was made)
```

The key a contact uses to ring your message doorbell. There is no mailbox:
a message waits in its sender's outbox until you are reachable. While it waits,
the sender's app (or any client, through the daemon's `peer.doorbell`) asks the
edge to send you one alert push ("New message") so your phone wakes up and
comes online. The push carries only the sender's name and
account id, sealed to this key, so the edge and Apple see neither of them,
and signed with the sender's account key, so the phone knows who rang: every
contact holds the same doorbell key and could otherwise seal anyone's name
and id. The phone's notification extension opens it, checks the signature,
and shows the phone's own name for that contact.

- Sealing: `idfon-seal` (crates/idfon-seal), hybrid post-quantum: X-Wing
  (ML-KEM-768 + X25519) to the key, then HKDF-SHA256 with info
  `idfon-doorbell/2` to a single-use ChaCha20-Poly1305 key. The sealed blob is
  the 1120-byte X-Wing ciphertext followed by the AEAD ciphertext and tag,
  base64 (about 1.7 KB; the edge accepts up to 2560 characters). The
  plaintext (`idfon_seal::doorbell`) is `sender (32 bytes: the Ed25519 public
  key behind the sender's peer id) || sent_at (8, big-endian Unix seconds) ||
  signature (64) || name (UTF-8, at most 64 characters)`. The signature, by
  the sender's account key, covers `"idfon-doorbell/2 sender\n" ||
  SHA3-256(the recipient's doorbell key) || sent_at || name`, so a doorbell
  opens only for the key it was sealed to and only within two days of
  `sent_at` (five minutes ahead at most).
- Only the daemon seals (it holds the account key): the apps ask it with
  `doorbell.seal`, the CLI and agents ring with `peer.doorbell`. The apps and
  the iPhone's notification extension open with `idfon_doorbell_open` (the
  C ABI). The extension shows a name only for a sender that signed and is
  one of your contacts, never for a blocked one, and never the name the push
  carries; otherwise the push stays a plain "New message".
- A phone replaces its doorbell key when it blocks someone or deletes all
  its data, and sends the new key to every other contact: the blocked
  contact's copy stops opening.
- `IDFON-DOORBELL/1` (a 32-byte X25519 key, HPKE) is gone: a recording of
  its pushes would open once X25519 falls to a quantum computer. Receivers
  ignore it, and a stored X25519 key no longer rings.
- An app sends its key once to each contact, and again when the key changes.
  Durable (outbox). A receiver ignores a `key` that is not a valid X-Wing
  public key, and keeps a key only if it is newer than the one it holds for
  that contact: a later `issued_at`. A key without `issued_at` never
  replaces one that has it; between keys without it (apps before
  2026-12-20) the last one received wins. An `issued_at` later than the
  receiver's clock counts as the time it arrived, so a sender's clock that
  ran ahead can't hold back its next key. Without this, a reordered or late
  copy of an old key overwrote the new one and rings went silent. Old
  receivers read only `key=` and ignore the line. The daemon keeps the key
  on the contact (`doorbell_key` and `doorbell_key_issued_at` in
  `peer.show`).
- A sender rings a contact's doorbell at most once every ten minutes while
  messages wait, and not at all without their key. The edge route and its rate
  limits are in idfon-edge (`/_push/doorbell`).
- The woken phone tells the sender it is here (`IDFON-PRESENCE/1`):
  `state=online` only to a sender in its presence audience, `state=offline` to
  anyone else. Any message from the phone makes the sender's outbox due, so
  either one works, and `offline` shows nothing. The sender's outbox then
  delivers, and the real message's notification replaces the doorbell's.

### Knock — `IDFON-KNOCK/1`

```
IDFON-KNOCK/1
id=<unique id>
answer=now
```

"Free to talk?": a one-tap question before a call. Without `answer` it is the
question. The answer repeats the question's `id`, with one of these values:

- `now`: call me now.
- `soon`: in about ten minutes. The asker's app reminds them then.
- `text`: I'd rather text.

Durable (outbox). A receiver ignores an `answer` it does not know. The apps show
the question as a card with the three answers (and as a notification whose
actions answer it), and the answer as a card. A `now` answer has a Call action.

### Card — `IDFON-UI/1`

```
IDFON-UI/1
payload=<base64 of JSON>
```

A small piece of interactive UI sent by a peer or an agent. It shows in the
conversation as a row with a title and up to a few actions.

```json
{
  "kind": "poll",
  "id": "<unique card id>",
  "title": "Lunch?",
  "subtitle": "Pick one",
  "glyph": "fork.knife",
  "actions": [{"id": "pizza", "title": "Pizza"}, {"id": "no", "title": "Not today", "role": "destructive"}],
  "detailURL": "https://…",
  "data": {"any": "string pairs"},
  "fields": [{"id": "name", "label": "Name", "placeholder": "Your name", "value": ""}],
  "slot": "sheet"
}
```

- `kind` and `id` are required. Everything else is optional.
- `glyph` is an SF Symbol name.
- `role` is `destructive` or absent.
- `detailURL` is an http(s) page the card opens full screen.
- `data` holds kind-specific strings.
- `fields` makes the card a form. The apps open it in a sheet, and what the
  person types goes back with the action they pick (`values=` below). `value`
  is filled in to start with.
- `slot: "sheet"` is for calls: while the receiver is in a call with the sender
  and lets them show things during calls, the card opens over the screen by
  itself (the call companion). Otherwise it waits in the conversation like any
  card.
- A card sent again with the same `kind` and `id` replaces the earlier one, so a
  sender can change a card in place (a companion that moves to its next step).
- A client draws the kinds it knows with their own renderer. Every other kind
  still shows, as the generic card: title, subtitle, glyph and actions. A client
  that cannot act on cards may show only the title.
- `kind: "ask"` is an approval request (`idfon ask` in idfon-sdk): actions
  `allow` and `deny`, title the question, subtitle the detail. Besides the
  generic card, the iPhone shows it as a notification whose Allow (after Face
  ID or the passcode) and Deny answer from the lock screen. The asker sends it
  durable and rings the doorbell when it waits. When nobody answers in time,
  the asker sends the card again with no actions and an "Expired" subtitle;
  the phone then removes the notification.

### Card answer — `IDFON-UI-ACTION/1`

```
IDFON-UI-ACTION/1
card=<card id>
action=<action id>
values=<base64 of a JSON object>
```

The action a person chose on a card. It is sent back to whoever sent the card,
and it is never shown as a message. Durable (outbox).

- `values` is present only when the card had fields and something was typed:
  `{"<field id>": "<text>"}`.
- `card=compose` is a request with no card before it: the person picked one of
  the sender's advertised actions from the + menu (the `actions` list in a
  contact's `idfon.json`, see idfon-sdk `docs/voice-agent.md`). The contact
  answers with a card.

### Group invite — `IDFON-GROUP/1`

> Replaced by `IDFON-GROUP/2`, which the daemon owns (docs/protocol.md
> "Groups"). The daemon neither reads nor sends `/1`; what follows is how
> apps before that worked.

```
IDFON-GROUP/1
payload=<base64 of JSON>
```

The whole group as it now is, sent 1:1 to each member whenever a group is
created or changes (room membership is local to each daemon, see
`chatrooms.md`). Sent scoped to the room (`conversation` = the room id), so
members who are not each other's contacts can still be told. Durable.

```json
{
  "id": "<room id>",
  "name": "Weekend",
  "icon": "🍝",
  "repo": "<optional repository link>",
  "kind": "group",
  "members": [
    {"id": "<account id>", "name": "Ann", "endpointId": "<endpoint id>", "endpointAddr": "<address JSON>",
     "deviceSet": "<the account's signed device set>"}
  ],
  "removed": ["<account id>"],
  "photo": "<base64 of a square JPEG, 192 px>"
}
```

- `members` lists everyone, the sender included, as far as the sender can
  describe them: someone it has no record of is passed on as the last invite
  described them, or by `id` alone. A sender who is leaving sends the list
  without themselves.
- `deviceSet` is the member's set (`d1.…`, `multi-device.md` §5), from the sender's record of
  them or, for the sender, its own card. A phone's endpoint key is not its
  account key, so the endpoint alone proves nothing: `peer.add` refuses a
  member without the set. Builds before 2026-12-23 didn't send it, and only
  members who were already contacts met. A receiver that was refused then adds
  them from the next invite that has it.
- `removed` lists who was taken out of the group and not put back (the newest
  64). Whoever is in neither list stays: the sender couldn't tell. An invite
  without `removed` is from a build before 2026-12-23, and in it a member left
  out was removed.
- A receiver accepts a new group only from an unblocked contact (or from the
  person whose group link it opened, see "Group links"), and a change only
  from a current member. From a blocked member only a change to a group both
  are in counts, or the two member lists would part.
- A member the receiver doesn't know is added as a peer (`peer.add` with
  `device_set`) with message grants
  scoped to that room (`access.grant` with `conversation`), and is not shown as
  a contact. Peer names are unique, so one whose name is taken is added under
  another ("Ana (3f9a2c)"); that name is local, and invites carry the one on
  the member's own card when the sender knows it.
- `kind` is `group`, or `project` when the group has an icon or repository.
- `photo` is the group photo, `""` when the group has none. A sender that
  doesn't carry photos leaves it out, and the receiver keeps the photo it has.
  The iPhone app refuses one over 100 KB or that isn't a picture.

### Mention — `IDFON-MENTION/1`

```
@Ann Lee lunch at 1?
IDFON-MENTION/1
payload=<base64 of JSON>
```

Who a group message names. It follows the message text in the same message
(the text, then a line break, then the envelope), so a client that splits off
envelopes still shows the text, and the text keeps each mention as the `@Name`
it was written as.

```json
[{"id": "<member id, as in IDFON-GROUP/1>", "name": "Ann Lee"}]
```

- `name` is the name as written after `@`, a whole word: `@Ann` is not in
  `@Anna`.
- The sender lists only the members still written in the text.
- A receiver named in it (`id` is its account id) is alerted even when the
  group's alerts are hidden.
- Agents get the text without it (`eve-idfon`).
- A receiver keeps the first 50 mentions, drops any name longer than 128
  UTF-16 units, and looks for none in a text longer than 16,384 UTF-16 units.

### Link preview — `IDFON-LINK/1`

```
look at this https://example.com/a
IDFON-LINK/1
url=https://example.com/a
title=<base64 of the UTF-8 title>
image=<base64 of a JPEG>
```

A preview of the first web link in the text, fetched by the **sender**. It
follows the text like a mention (both may follow the same text), so the
receiver shows it without fetching anything, and the site never learns who
received the link.

- `url` is the text's first web link, as a link detector reads it (a bare
  `example.com/a` gets the scheme the system gives it). A receiver keeps the
  preview only when `url` is the first web link of the text (of a reply's own
  words, not its quote), comparing without the scheme; otherwise it drops it.
- The receiver names the site by the link's own host, never by anything in
  the envelope: the title and the picture are the sender's word, the domain
  is not.
- `title` is required, one line, at most 200 characters.
- `image` is optional: a JPEG of at most 40 KB (the iPhone app sends at most
  600 px on the longest side). A larger one, or one that isn't a JPEG, is
  dropped and the preview shows without it.
- Edits don't carry one; a receiver hides a preview once an edit removes its
  link. The iPhone app's You → Privacy → Link Previews stops it fetching.
- Agents get the text without it (`eve-idfon`); the Mac app shows only the
  text for now.

### Sender's name — `IDFON-FROM/1`

```
Hi, it's Maya from the climbing gym
IDFON-FROM/1
name=<base64 of the UTF-8 name>
```

The sender's name, for someone who may not have them in People yet: the
person who added you from your card and writes first reaches you as a
message request (protocol.md "Contact requests"), and without it the request
could only show a short id. It follows the text of a 1:1 text message like a
mention, while the sender has received nothing from that person; once
they've written back, it stops.

- `name` is the name on the sender's card for that chat (their identity's
  name), one line, at most 60 characters.
- It is the sender's word. A receiver uses it only for a message request: the
  request shows it with the short id beside it, and Add to People starts
  with it. A contact keeps the name you gave them; a later `name` changes
  nothing.
- Agents get the text without it (`eve-idfon`).

### Introduction notice — `IDFON-INTRO/1`

```
IDFON-INTRO/1
to=<recipient peer id>
name=<the recipient's name as the introducer has it>
```

Sent by the introducer to the person introduced when they share that
person's card one way (`contact.introduce` without `mutual`, see
`protocol.md` "Introductions"): "Don shared your card with Bob". A share
with no known recipient (share sheet, QR, file) leaves both lines out: "Don
shared your card". A both-ways introduction sends no notice; each side's card
says it. Durable (outbox).

The receiver shows it as a system line in the chat with the introducer; the
sender's own chat shows "You shared Stella's card with Bob" from its own
record. At most 20 notices a day from one introducer are shown; more collapse
into one line. It is an envelope, so it reaches only someone who has the
introducer as a contact (envelopes from strangers are refused, not held).
The daemon does not interpret it. Agents drop it.

### Sharing preference — `IDFON-SHARE/1`

```
IDFON-SHARE/1
share=ask
```

`share=ask` (Ask Contacts Not to Share My Card) or `share=ok`. Sent to every contact
when it changes and once to new contacts. Durable (outbox). A contact counts
as told only once the send is delivered, and one still waiting in the
outbox isn't sent again. A durable send fails when the receiver refuses it
for good (you aren't their contact yet, or they blocked you) or the contact
was gone when it retried; that value isn't sent again until it changes or
a 1:1 message arrives from them, which says they take it now. One that
expired, was cancelled or that the daemon no longer knows may have landed
or not, so the current value goes again at the app's next pass. When the
value changes while a send is still waiting, the app cancels that send
first: two queued sends can land in either order. The receiver
records it with `peer.update { ref, share }` (`Peer.share`). Your card
carries it too (`share: "ask"` in the contact ticket, absent = ok, set with
`identity.update { share }`) for people who add you later. It is advisory:
a sharer's app reminds them "Stella asked people not to share their card.
Share anyway?", and nothing enforces it. The daemon does not interpret the
envelope. Agents drop it.

### Voice message — `IDFON-RECORDING/1`

```
IDFON-RECORDING/1
id=<uuid>
codec=opus
channels=1
sample_rate=48000
duration_ms=4200
sender_id=<endpoint id>
ticket=<blob ticket>
```

The audio is a blob (`blob.put`, then `ticket=`): an **Ogg Opus** file (RFC
7845), mono, speech at about 24 kbps in 20 ms packets, so about 185 KB a
minute. The ID header's pre-skip is the encoder's lookahead, and the last
page's granule is trimmed to the real length. `sample_rate=48000` is the
rate Ogg Opus decodes at; the header's input rate says what was recorded (the
apps record 16 kHz). `duration_ms` is what the row shows before the audio
arrives.

The apps encode with `idfon_voice_message_encode` and decode with
`idfon_voice_message_decode` (iroh-c-ffi, `idfon_media::voice_message`):
libopus, a 30-minute cap, and every page's structure and CRC checked, since
the file comes from the sender. Agents and the CLI read the same files
(eve-idfon-voice `recordingToPcm24k`). Receivers tell the format from the
bytes (`OggS`), not from `codec=`; messages sent before 2026-12 are 16 kHz
16-bit WAV (`codec=pcm`, `RIFF`), which still play. A reference to an artifact
can follow the envelope (`IDFON-REF/1`).

### Holler — `IDFON-HOLLER/1`

A holler plays one of the sender's recorded phrases out loud on the
recipient's phone, as the notification's own sound, so it sounds with idfon
closed. The sender records the phrases ahead of time; they reach the
recipient's phone peer to peer in this envelope, and her phone keeps each as
a prepared sound file. Hollers are 1:1 only. A holler itself is one push,
like a stone thrown: the edge carries only the sealed holler, as the payload
of an ordinary doorbell; her phone plays it or it fails. Nothing is
downloaded or decoded then, and nothing is delivered later.

```
IDFON-HOLLER/1
action=allow
level=none|urgent|all
have=<phrase id>.<digest>,…
```

```
IDFON-HOLLER/1
action=phrase
id=<uuid>
text=<one line>
audio=<base64 Ogg Opus>
```

```
IDFON-HOLLER/1
action=unphrase
id=<uuid>
```

```
IDFON-HOLLER/1
action=played|failed
ref=<holler id>
reason=not_allowed|urgent_only|stale|too_soon|busy|missing|sounds_off
```

A phrase's `digest` is the first 16 bytes (32 hex characters) of the
SHA-256 of its Ogg audio.

- `action=allow` (recipient to sender): what the sender of this envelope
  lets the receiver holler. `none`: no hollers (Off). `urgent`: only hollers
  marked urgent play (Urgent Only); the rest fail. `all`: both. `have` lists the receiver's phrases that the
  sender of this envelope keeps, as `<phrase id>.<digest>` (empty: none).
  Sent when the setting changes and after the phone stores or removes a
  phrase. The receiver keeps the latest per contact; a phrase counts as on
  the other phone once `have` names its digest, and only such phrases can
  be hollered. Durable (outbox).
- `action=phrase` (sender to recipient): adds or replaces phrase `id`.
  `text` is the line her notification shows: one line, at most 60
  characters. `audio` is the recording, encoded as a voice message (Ogg
  Opus, `IDFON-RECORDING/1`), at most 10 s. Up to 8 phrases per contact.
  Sent when the sender saves a phrase, and again when the recipient's
  `have` lacks one it has (at most once an hour per phrase). The recipient
  keeps a phrase only from a sender she allows and only after checking the
  audio; turning a sender Off deletes his phrases there, and an `allow`
  with an empty `have` brings them back. Durable (outbox).
- `action=unphrase` (sender to recipient): deletes phrase `id`. Durable
  (outbox).
- `action=played|failed` (recipient to sender): what the recipient's phone
  did with the holler `ref` names (the id in its seal). `played`: the phone
  handed the phrase's prepared sound to iOS as the notification's sound
  (whether it sounded, under the Silent switch, no app can tell). `failed`:
  it didn't play, and the phone shows nothing of it. Sent by her app once it
  runs. A receiver keeps the latest per holler.
- `reason` (`failed` only, optional): why. `not_allowed` (the recipient
  has hollers from the sender Off), `urgent_only` (she allows urgent ones
  only and this one wasn't), `stale` (it arrived over two minutes after
  `sent_at`), `too_soon` (too soon after the sender's last holler), `busy`
  (she was in a call), `missing` (her phone lacks that phrase, or has
  another digest for it), `sounds_off` (idfon's notification sounds are off
  in her Settings). A receiver reads an unknown reason as none.

None of it is chat history: each app keeps a holler card of its own (the
sender's, with what it knows; the recipient's, for one that played).
Builds that don't know the header drop it as an unknown envelope. The daemon doesn't interpret it, and agents drop
it.

**The holler doorbell.** The sender's app asks its daemon to seal the holler
(`doorbell.seal` with `holler {urgency, id, phrase, digest, text}`) and
rings the recipient's doorbell with it as the sealed payload, with
`separate: true` so its push neither replaces nor is replaced by the pair's
other doorbells. The edge sends its usual doorbell push and knows nothing
holler-specific: it holds no audio.

- Sealing: `idfon-seal` `holler`, as the doorbell (X-Wing to the
  recipient's doorbell key) with info `idfon-holler/1`. The plaintext is
  `sender (32 bytes: the Ed25519 public key behind the sender's peer id) ||
  sent_at (8, big-endian Unix seconds) || signature (64) || urgency (1: 1
  normal, 2 urgent) || holler id (16, a UUID's bytes) || phrase id (16) ||
  phrase digest (16) || text length (1) || text (UTF-8, at most 60
  characters, one line) || name (UTF-8, at most 64 characters)`. The
  signature, by the sender's account key, covers `"idfon-holler/1
  sender\n" || SHA3-256(the recipient's doorbell key) || sent_at ||`
  everything after the signature, so no one holding the recipient's key
  can holler as the sender or point a holler at another phrase or text.
  The largest is about 2.4 KB of base64, within the edge's doorbell cap.
- It opens, through `idfon_holler_open` (the C ABI), for as long as a
  doorbell does: two days after `sent_at`, five minutes ahead at most. The
  phone decides itself whether it is fresh enough to play. A holler is not
  a doorbell: `idfon_doorbell_open` refuses it, and the other way round.
- The recipient's notification extension opens it, records the holler id
  before anything that can fail, decides (her setting, staleness, spacing,
  a call), and sets the phrase's prepared sound file as the notification's
  sound, with the text as its body. A phrase it lacks, or a refusal, fails:
  the phone shows nothing (iOS's notification filtering; until the app has
  it, a silent notification). As with the doorbell, it names only a signed
  sender that is a contact.

## Group links

A group link lets someone who isn't a contact yet ask to join a group. It is
an app convention on top of contact requests (`protocol.md`, "Contact
requests"); the daemon knows nothing about it.

### The link

```
https://idfon.net/go/join/<payload>
idfon://join/<payload>
```

`<payload>` is base64url (no padding) of:

```json
{"v": 1, "room": "<room id>", "name": "Weekend", "contact": "idfon://add/<card>", "token": "<hex>"}
```

- `contact` is the inviter's card link (`contact-exchange.md`), so the joiner
  can add them.
- `token` is 16 random bytes as hex. The inviter's app makes it the first time
  it shares a link to that group and keeps it; the token travels only inside
  the link and the join request below. Resetting the link makes a new one, and
  links with the old token stop working; so does taking someone out of the
  group, for everyone who shared a link to it, or the one removed could come
  straight back with the link they joined by. It is the app's check, not a
  daemon capability.

### Joining

The joiner's app asks first, then:

1. Adds the inviter as a peer from `contact`, unless they already are one. An
   inviter known only this way stays out of the contact list, like a group
   member.
2. Sends the inviter one plain-text message whose **last line** is the join
   line:

   ```
   Ann would like to join “Weekend”.
   idfon-join: <room id> <token> <joiner's name>
   ```

   The first line is for people: an app that doesn't know group links shows
   it as an ordinary request. Only the last line counts. The name is the rest
   of that line after the token (newlines in it become spaces).
3. Remembers that it asked this inviter for this room, and accepts that one
   group invite (`IDFON-GROUP/1` for that room, from that inviter) even though
   the inviter isn't a regular contact. Any other group from them is still
   ignored.

**Why plain text.** The joiner isn't a peer of the inviter's identity yet. From
an unknown sender, the inviter's daemon holds only plain text, as a contact
request, and refuses every `IDFON-*` envelope. So the request can't be an
envelope; it is a sentence with a machine-readable last line.

### Letting them in

The inviter's app reads held requests (`request.list`, on a `contact.request`
event). It lets one in without asking only when a held text ends in a join line
whose token is that group's current token on this device. Then it:

- accepts the request scoped to the group: `request.accept { request_id, name:
  <joiner's name>, conversation: <room id> }`. The joiner gets message grants
  for that room only, like a member met through a group, and stays out of the
  contact list. Held messages outside the room are dropped, the join text
  included, so it never becomes a chat message.
- adds them to the room and sends the group to every member (`IDFON-GROUP/1`,
  above), which is how the joiner learns they're in.

A join line with a wrong or old token is an ordinary request, left for the
person to accept, delete or block. A join from someone who is already a
contact arrives as a normal `message.received` with no conversation; with a
valid token the app adds them the same way and doesn't show the text.

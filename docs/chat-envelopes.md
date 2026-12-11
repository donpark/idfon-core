# Chat envelopes

The small messages the apps exchange around a conversation: typing, read
receipts, reactions, edits, unsends, link previews, presence, profile photos, doorbell keys, "free to
talk?" knocks, cards, group invites, mentions, introduction notices and
sharing preferences. Each one is a whole message by itself (never mixed with
text), except a mention and a link preview, which ride after the text they
belong to. They are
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
(`visibility.audience { aspect: "presence" }`, see `identity.md`), with one
attempt and never queued. The receiver shows someone as online for a few
minutes after their last `online`, or after any message from them. A
contact who just came online may get an `online` back, so both see each other.

### Profile photo — `IDFON-PROFILE/1`

```
IDFON-PROFILE/1
photo=<base64 of a small square JPEG>
```

Your photo, sent to the contacts allowed to see it
(`visibility.audience { aspect: "photo" }`) when it changes, when they become
allowed, and once to new contacts. An empty `photo=` removes it: it's sent to
anyone who had it and no longer may. Durable (outbox).

### Doorbell key — `IDFON-DOORBELL/2`

```
IDFON-DOORBELL/2
key=<base64 of a 1216-byte X-Wing public key>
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
  Durable (outbox). A receiver keeps the latest key per contact and ignores a
  `key` that is not a valid X-Wing public key. The daemon keeps it on the
  contact (`doorbell_key` in `peer.show`).
- A sender rings a contact's doorbell at most once every ten minutes while
  messages wait, and not at all without their key. The edge route and its rate
  limits are in idfon-edge (`/_push/doorbell`).
- The woken phone tells the sender it is here (`IDFON-PRESENCE/1`). The
  sender's outbox then delivers, and the real message's notification replaces
  the doorbell's.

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
    {"id": "<account id>", "name": "Ann", "endpointId": "<endpoint id>", "endpointAddr": "<address JSON>"}
  ],
  "photo": "<base64 of a square JPEG, 192 px>"
}
```

- `members` lists everyone, the sender included. A sender who is leaving sends
  it without themselves; a member left out by someone else was removed.
- A receiver accepts a new group only from an unblocked contact (or from the
  person whose group link it opened, see "Group links"), and a change only
  from a current member.
- A member the receiver doesn't know is added as a peer with message grants
  scoped to that room (`access.grant` with `conversation`), and is not shown as
  a contact.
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

`share=ask` (Ask Before Sharing My Card) or `share=ok`. Sent to every contact
when it changes and once to new contacts. Durable (outbox). The receiver
records it with `peer.update { ref, share }` (`Peer.share`). Your card
carries it too (`share: "ask"` in the contact ticket, absent = ok, set with
`identity.update { share }`) for people who add you later. It is advisory:
a sharer's app asks "Stella asked to be asked before her card is shared.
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

A **holler** is a voice message with two more lines:

```
holler=low|normal|urgent
sent_at=<unix seconds>
```

The recipient's phone may play it out loud by itself, locked or not, if
the recipient allows hollers from the sender. `holler=` is the sender's
urgency, and it is only advisory. The recipient's phone caps it at what the
recipient allows, and decides whether, where, how loud and how often it
plays. A phone that doesn't know these lines, or doesn't allow hollers,
shows a plain voice message. `sent_at` lets the phone drop a holler that
arrives late. Only 1:1 messages holler; a group message with these lines
is a plain voice message.

The voice plays as the notification's own sound, so it sounds with idfon
closed. As it sends the message, the sender rings a **holler doorbell**:

1. It encrypts the clip with a fresh 32-byte key (AES-256-GCM; the sealed
   box is `nonce (12) || ciphertext || tag (16)`), names it by the SHA-256
   of those bytes, and asks its daemon to seal a holler (`doorbell.seal`
   with `holler`, `clip_digest`, `clip_key`; idfon-seal `holler`,
   `idfon-holler/1`). The holler carries the urgency, the digest and the
   key, signed with the sender's account key and sealed to the recipient's
   doorbell key.
2. It posts the sealed holler and the encrypted clip to the recipient's
   edge (`/_push/doorbell` with `holler` and `clip`). The edge keeps the
   clip in memory for two minutes under its digest and sends an alert push
   that carries the holler and the digest, if the recipient allows hollers
   from the sender. Otherwise it sends the usual doorbell.
3. The recipient's notification extension opens the holler, fetches the
   clip (`GET /_push/clip/<digest>`), checks its digest, decrypts it, and
   plays the Holler cue and the voice as the notification's sound.

The edge holds only ciphertext and can't swap the clip: the digest is
signed. The clip's plaintext is a header, an empty line, then the audio:

```
IDFON-HOLLER-CLIP/1
ref=<message key>
duration_ms=<n>

<AAC audio in an MPEG-4 (.m4a) file>
```

`ref` is the voice message's key, so the recipient's phone can send the
receipt below before the message itself arrives. The urgency the phone acts
on is the one in the holler, capped at what the recipient allows; the
envelope's lines say the same for a phone that reads the message first.

### Holler — `IDFON-HOLLER/1`

```
IDFON-HOLLER/1
action=allow
level=low|normal|urgent|none
```

```
IDFON-HOLLER/1
action=played|heard|unplayed
ref=<message key>
reason=not_allowed|stale|too_long|too_soon|busy|failed
```

This envelope goes between the two phones of a holler. Neither form is
chat history.

- `action=allow`: the highest urgency the sender of this envelope allows
  from the receiver (`none`: no hollers). The phone sends it to a contact
  when the recipient changes the setting. The receiver keeps the latest
  value per contact and offers Holler only when it allows one. Durable
  (outbox).
- `action=played|heard|unplayed`: what became of the holler `ref`
  names. `played`: the phone handed the cue and the voice to iOS as the
  notification's sound. `heard`: the recipient opened idfon (or tapped the
  notification) after that. `unplayed`: it stayed a plain voice message,
  or the clip couldn't be fetched or played (`failed`). A receiver keeps the latest state
  per message, and a late `played` never replaces `heard`.
- `reason` (`unplayed` only, optional): why. `not_allowed` (the
  recipient doesn't allow hollers from the sender), `stale` (it arrived
  over two minutes after it was sent), `too_long` (over 28 s: a
  notification sound must be under 30 s with the cue),
  `too_soon` (too soon after the sender's last holler), `busy` (a call or
  another holler was in progress), `failed` (the phone couldn't play it).
  Older builds send none; a receiver reads an unknown reason as none.

Builds that don't know the header drop it as an unknown envelope. The
daemon doesn't interpret it, and agents drop it.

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
  links with the old token stop working. It is the app's check, not a daemon
  capability.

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

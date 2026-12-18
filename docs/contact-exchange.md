# Contact exchange (vCard, NameDrop substitute)

> **Status:** P0–P2 implemented (CLI + daemon + both apps). Apple's NameDrop
> itself is closed to third-party apps; this is the supported substitute.

## Why not NameDrop

NameDrop (iOS 17+) is system-level (NFC/AirDrop) and exchanges only name,
poster, and phone/email — with the system Contacts app, never with a third
party. There is no API to trigger, extend, or receive it, and CoreNFC is
reader-mode only on iOS. AirDrop routes a `.vcf` by its UTI (`public.vcard`)
straight into the Contacts import wizard — no app can intercept it.

So the card must **resolve itself from inside Contacts**: it carries the idfon
ticket twice (codec: `crates/idfon-protocol/src/vcf.rs`):

- `X-IDFON-TICKET` — the ticket token, for direct `.vcf` → idfon import.
- `URL:idfon://add/<base64url>` — a standard `URL` property (survives the
  Contacts round-trip, which may strip unknown X- properties) that deep-links
  into the app and adds the contact when tapped.

```text
give                          AirDrop / .vcf file           receive
idfon contact export  ──────►  OS routes on UTI  ──────►  Contacts wizard
My Card (QR + Share)                                          │
app "Share Contact Card"                                      ▼
                                                     saved into a contact
                                                              │
                    tap the idfon URL / open in Idfon / scan QR
                                                              ▼
                                    idfon://add/<ticket> → confirm → peer.add
```

## Surfaces

| Surface | Where |
|---|---|
| Codec (fold/escape/base64url, the add envelope with `intro`) | `crates/idfon-protocol/src/vcf.rs` (tests: `tests/vcf.rs`) |
| `contact.export {ref?, direct?}` → `{vcard, link}`, `contact.import {text}` → `{peers}` | daemon (`docs/protocol.md` "Contact exchange"); `peer.add` also accepts `contact_ticket` and names the peer from its `label` |
| Short links (`https://idfon.net/c/<slug>`): `contact.link` publishes a relay-only card, introduction or invite link to the edge, `contact.resolve` reads one back into its add link | daemon (`docs/protocol.md` "Short links"; idfon-home `docs/public-links.md`) |
| Swap tokens: an invite (`contact.link {invite}`) or QR code (`contact.export {swap}`) carries one; adding from it (`peer.add {swap}`) brings it back on the first message, and the owner's daemon adds the sender in return | daemon (`docs/protocol.md` "Swap tokens"; idfon-home `docs/contact-sharing-ux.md` 2a) |
| CLI `idfon contact export [--peer REF] [--direct] [--out F]` / `idfon contact import [FILE\|-]` | `crates/idfon-cli` |
| `idfon://add/<base64url>` verb | `IdfonURL` (both apps); iOS `SceneDelegate`, mac `AppDelegate` |
| My Card (QR + Share + Save to Contacts) | iOS Contacts tab → Add menu → "My Card"; mac sidebar → "My Card…" (exports the named identity's card; `identity: "anonymous"` exports the anonymous one) |
| Share an identity's card (any line) | iOS Identities list → tap a row (swipe "Ticket" copies the raw ticket token); mac sidebar → identity submenu → "Share Contact Card…" |
| QR scan | iOS Add menu → "Scan QR Code" (mac has no scanner; show the code and let the phone scan); the scanner decodes the whole envelope, so `capability`/`auth` ride along like a tapped link |
| `.vcf` document open ("Open in idfon") | `CFBundleDocumentTypes` (`public.vcard`) in both Info.plists |
| Save to system Contacts (name + idfon URL) | `CNContactStore` (`NSContactsUsageDescription` in both Info.plists) |
| Share a peer's card | iOS contact detail → "…" menu; mac contact context menu |

The apps delegate all codec work to the daemon RPCs; the only client-side
decoding is base64url of the deep-link payload.

## Approval modal (the add flow)

Tapping an `idfon://add/` link opens the approval modal: the name is editable
(rename before adding) and the user either adds or **denies**. A public or
self-service contact carries the holder's ticket in the same envelope, as the
**`rcan` token string** (a JSON ticket document is not a credential):

```json
{ "contact": …, "capability": "<base32 rcan token>" }
```

The app stores that token under the contact's peer id, so one add both makes
the contact callable and carries its voice route. A stored value that is not a
parseable `rcan` token (for example the old page's JSON document) is ignored
and removed on read, so it is never sent as a credential. A protected
contact's
envelope carries an `auth` block instead of a capability ticket:

```json
{ "contact": …, "auth": { "kind": "code", "label": "Admission code",
  "criteria": "…", "url": "http://<host>:<port>/redeem", "code": "AB12CD" } }
```

An **introduction** (someone shared a contact's card with you, signed by
them; `protocol.md` "Introductions") rides in the same envelope as `intro`,
the token object:

```json
{ "contact": …, "intro": { "v": 1, "introducer": "<peer id>", "introducer_name": "Don",
  "subject": "<card owner's peer id>", "recipient": "<peer id>" | null,
  "issued": 1795575000, "note": "…", "sig": "<hex>" } }
```

`contact.introduce` builds this link (and a vCard whose `URL` is the link and
whose `X-IDFON-TICKET` is the card). The modal asks the daemon what it means
with `contact.inspect { link }` and shows "Introduced by Don" (a check mark
when `intro.valid` and `intro.introducer_is_contact`) and the note; adding
passes it on as `peer.add { contact_ticket, intro }`. An `intro` that is not
valid is ignored and the contact is still added. The card itself may carry
`share: "ask"` (its owner asked people not to share it).

The modal shows the agent's `criteria`, and the admission code — a per-load,
one-shot nonce embedded in the QR and the tap link, so the link is safe to
fire off directly — is redeemed (`POST {code, subject}` with the device's own
peer id) for the sender-bound capability ticket — the `radio-admit.sh`
contract (`allowed-peers` + `ticket --subject <peer>`) with no console
round-trip. A code is typed only when an envelope leaves `code` out. Codes
are one-shot.

## The test-contacts page (testing without pairing)

`node scripts/test-contacts-page.mjs --serve` renders every holder identity
under `~/.idfon` as a list on the local network; a row expands into its QR +
tap link, so the phone never faces a grid of scannable codes at once. Public
agents get subject-less tickets in the link; protected ones get the per-load
admission code embedded in the link, redeemed on tap. This replaces the
`-pair` / `-pair-ticket` + `devicectl` pairing dance for testing (see
`docs/live-radio.md` "Pairing the iPhone"); the holder's sender binding
stays.

## Policy notes

- Imports apply the same default grants as Add Contact (the four chat
  capabilities); the CLI `contact import` does not grant (CLI parity with
  `peer add`).
- `contact.import` upserts per card (re-import is idempotent) and aborts on a
  card that fails `peer.add` validation; foreign vCards are skipped.
- Capability tickets are **subject-bound** (`ticket.subject == sender peer id`
  at the holder's ingress): a device whose peer id rotates (reinstall) must
  re-redeem. The public page's subject-less bearer survives identity churn —
  that is what makes public stations robust for testing.

## Open items / risks

- Whether Apple's Contacts preserves `URL` verbatim across its own re-export is
  unverified on-device (high confidence; X-properties are not trusted at all,
  hence the two slots). One manual AirDrop round-trip confirms.
- QR scanning on macOS is out (no camera UX); phone scans the mac's code.
- Matching NameDrop'd contacts (phone/email) to peers needs phone/email in the
  peer model — deferred; the tap-through URL covers the flow.

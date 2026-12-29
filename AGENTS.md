# Agent notes: idfon-core

## Documentation

Start at **`docs/README.md`** (the index) and read only the entries relevant to
the task. Do not bulk-read `docs/`. If you add or materially change a doc,
update the index.

## Layout

- `crates/`: the Rust workspace (protocol, config, core, daemon, idfond, client,
  media, voice, h3, gateway, mcp, edge, director, iroh-c-ffi).
- `crates/iroh-c-ffi`: the C ABI behind `libiroh_c_ffi.dylib` / `.a`, which
  both apps link. Its artifact must be built before `idfond`.
- `swift/`: Swift packages the apps reference from `../idfon-core/swift/`.

## Where this lives

idfon-core is developed as a directory of a private repository, beside
idfon-sdk and the apps, and published from there to the public `idfon-core`
repo one commit at a time. A commit that touches this directory touches
nothing outside it, and its message is public.

Changes here can break idfon-sdk, idfon-ios and idfon-mac, which build this
directory from `../idfon-core`:

- After a change to a crate the SDK uses, run the SDK's tests from
  `../idfon-sdk` (its `cargo check` and `scripts/test-cli.sh` build this
  directory).
- After a change to `iroh-c-ffi`, `idfon-director` or `swift/`, rebuild the
  apps (`../idfon-mac/build.sh`, `../idfon-ios/build.sh`).
- `docs/build.md` maps a change to what must be rebuilt.

## Security invariants

Each was a real hole (security review 2026-11-26, in the private repo's
`docs/security-review-2026-11-26.md`) and has a test that fails if it comes
back. Do not weaken a guard to make a feature work; if a feature needs more
reach, design the authorization first and add a negative test.

- **A message names no person as its conversation.** Apps file a message under
  its `conversation`; one that holds a peer id is refused (`judge` in
  idfon-daemon's groups.rs), or a contact could write into the chat with
  another (`a_message_that_names_another_contact_as_its_conversation_is_refused`).
- **State sync is between the user's own devices only.** `idfon/sync/1` and
  `events.merge` apply a batch only when it is signed by the receiving
  identity's own account key and (over iroh) arrives from an endpoint enrolled
  for that account (`own_account`, `sync_sender_allowed` in idfon-daemon). A
  contact is a stored peer and can sign a batch with their own key; a batch can
  grant any capability (`mcp.transport` → `sh -c`) and rewrite or remove peers.
  Merged events take local cursors; never keep a sender's. A grant revoked
  since does not cross, nor devices older than the contact's newest set.
  Tests: `events_merge_refuses_a_batch_from_another_account`,
  `sync_admits_only_own_enrolled_devices`, `merged_events_take_local_cursors`,
  `a_sync_carries_what_can_be_applied_and_nothing_older`.
- **Call media is visible to call members only.** `LiveLayout`'s policy admits
  every peer with subscribe-anything, and on iOS the call rides the identity
  endpoint, whose id is on every contact card. So the call publication in
  `iroh-c-ffi` must use `Audience::Peers(CallState::audience)`, one per call,
  kept in sync with that call's own listen legs plus the peers it admitted
  (`media_live_admit`: only the device the answer to the call being dialed
  came from, the `endpoint_id` the daemon verified for that message, of a
  peer the invite already gave the ticket); a member of one call
  never sees another call's media. Never `LiveLayout::publish` or
  `Audience::Granted` for a call, and never a fixed broadcast name. Test:
  `only_call_members_can_subscribe_to_the_call` (re-run it on every iroh-live
  pin move).
- **Every endpoint negotiates hybrid post-quantum key exchange.** Build iroh
  endpoints with `idfon_core::relay::endpoint_builder()` (or `tls::builder()`),
  never `Endpoint::builder(presets::…)` or iroh-live's `EndpointConfig`/`MoqPreset`. iroh's presets prefer hybrid
  only since 1.7 and can't require it, and they skip our relay rules
  (`relay_map_only`, relay protocol v3). X25519 alone leaves recorded calls and
  messages decryptable once quantum computers can break X25519. Never offer a standalone ML-KEM group either; the
  X25519 half keeps the session safe if ML-KEM breaks. `tls.key_exchange =
  require-hybrid` drops the X25519 fallback; an unknown value must read as
  require, never as prefer. A refused dial must fail at once, not hang
  (n0-computer/noq#892, fixed in noq 1.7). Tests:
  `idfon_endpoints_agree_on_hybrid_post_quantum`,
  `prefers_hybrid_and_never_offers_standalone_ml_kem`,
  `key_exchange_defaults_to_prefer_and_fails_closed`,
  `requiring_hybrid_refuses_peers_without_ml_kem_promptly` (re-run it on
  every noq pin move).
- **Every other TLS client prefers hybrid post-quantum key exchange too.**
  reqwest and tokio-websockets (the speech and LLM providers a voice agent
  streams call audio to, the edge, OTLP) use rustls' process default: every
  process installs `tls::install_process_default()` first thing
  (`idfon_daemon::run_blocking`/`run`, idfon-mcp, the holder), before
  anything else can install one. Never install or enable `ring` as a rustls
  provider; telemetry's fallback is aws-lc with `prefer-post-quantum`.
  Tests: `the_process_default_prefers_hybrid`, `aws_lc_defaults_prefer_hybrid`.
- **What we encrypt outside iroh's TLS is hybrid post-quantum too.** The
  message doorbell and the holler (through the edge and APNs) and Transfer
  to New iPhone use `idfon-seal` (X-Wing: ML-KEM-768 + X25519), never X25519 or
  HPKE alone, and never ML-KEM alone. One implementation for every side: the
  daemon calls it directly; the apps and the iPhone's notification extension
  through its C ABI (`idfon_seal_*`). Tests: idfon-seal's tests (round trip,
  tampering, both ciphertext halves bind), `the_c_abi_round_trips`,
  `key_envelopes_parse_and_bad_keys_do_not` (an `IDFON-DOORBELL/1` X25519 key
  is refused), `the_longest_doorbell_fits_the_edge`.
- **A doorbell names its sender only with the sender's signature.** Every
  contact holds the same doorbell key, so the sealed name and id prove
  nothing (security review M3). `idfon_seal::doorbell` signs with the
  account key, binds the recipient's key and the time, and the phone opens
  only through `idfon_doorbell_open`. Never seal a doorbell outside the
  daemon or add a payload field the signature doesn't cover. Tests:
  `a_contact_cannot_ring_as_someone_else`,
  `a_doorbell_does_not_reseal_to_another_recipient`,
  `a_changed_name_or_time_breaks_the_signature`,
  `old_and_future_doorbells_do_not_open`,
  `the_doorbell_opens_through_the_c_abi`,
  `seal_request_signs_as_the_identity`.
- **A Markdown page names no neighbor on the reader's own network.** The apps
  fetch a page's `prev` and `next` ahead, without asking, so
  `markdown.render` returns only ones on a public host, or on the page's own
  (a page someone opened at home). Test:
  `prev_and_next_stay_off_the_local_network`.
- **A holler names its sender, phrase and text only with the sender's
  signature.** The edge carries a holler only as the sealed payload of an
  ordinary doorbell and holds no audio; the phrase plays from the
  recipient's own copy, which came peer to peer. Every contact holds the
  same doorbell key, so `idfon_seal::holler` signs the urgency, the holler
  and phrase ids, the phrase's digest, its text and the name with the
  sender's account key, bound to the recipient's key and the time, and the
  phone opens it only through `idfon_holler_open` (for as long as a
  doorbell). Never seal a holler outside the daemon or add a payload field
  the signature doesn't cover. Tests:
  `a_contact_cannot_holler_as_someone_else`,
  `a_swapped_phrase_or_text_breaks_the_signature`,
  `a_doorbell_is_not_a_holler_and_back`,
  `a_holler_ages_out_with_the_doorbell`,
  `the_largest_holler_fits_the_edge`,
  `the_holler_opens_through_the_c_abi`, `seal_request_seals_a_holler`.
- **Every endpoint requires relay protocol v3.** `tls::builder()` sets
  `min_relay_protocol_version(V3)`. With v2 or older, a relay we connect to
  can replay our handshake signature to another relay and disconnect us
  there. Don't lower it to reach an old relay; upgrade the relay to
  iroh-relay 1.6 and set its `relay_urls`. Test: `a_relay_without_v3_is_refused`.
- **No endpoint ever uses n0's relays or DNS.** n0's public relays are for
  development, and n0's preset also publishes every endpoint's address to
  n0's DNS. `tls::builder()` starts from no preset and sets
  `relay_map_only(true)` (our iroh fork), so iroh never contacts a relay
  outside the configured map, even one a peer's address names;
  `relay::apply` adds the map and `RelayLookup` (every id → our relays) in
  place of DNS. There is no default relay: an unset relay is an error, never
  a fallback; tests set `RelayConfig::disabled()` (`none`) or run a local
  relay. The one thing that adds to a running map is `relay_list`, from an
  unsigned DNS answer: it takes region ids only and builds
  `https://<region>.relay.idfon.net` itself. Never let that record name a
  host or URL. Tests: `an_answer_names_only_our_own_hosts`,
  `a_peer_on_another_relay_is_never_reached_through_it`,
  `a_stale_relay_address_connects_through_our_relay`,
  `no_relay_configured_is_an_error_not_a_default`.
- **Strangers never get a direct path (`relay-gate` builds).** iroh hands a
  device's IP addresses to anyone who connects (security review H10). With the
  feature, each identity endpoint carries a `direct_gate::DirectGate`, and
  only that identity's peers (contacts, room members, own devices) are
  allowed; the daemon refreshes the list in `Store::save`. Never allow an
  endpoint id because a remote asked for it (only stored peers count), never
  call `allow_nat_traversal` from a handler a stranger can reach, and keep
  `IDFON_DIRECT_PATHS=everyone` for agents and servers only. The feature is
  off by default until the device round. Tests (`--features relay-gate`):
  `a_stranger_stays_on_the_relay`, `we_dial_a_stranger_through_the_relay_only`,
  `allowing_a_remote_mid_connection_goes_direct` (idfon-core
  `tests/direct_gate.rs`), `saving_allows_direct_paths_to_contacts_only`
  (idfon-daemon).
- **Nothing ties the anonymous identity to the named one.** The daemon
  holds two identities, `default` and `anonymous` (`docs/identity.md`), each
  with its own key and endpoint. A contact is bound to one; whatever is aimed
  at them acts as it (`route_identity`): no wire message, card, link, ticket,
  doorbell or call from one identity may carry the other's account id,
  endpoint id, key or name, and inbound traffic on one identity's endpoint is
  judged against that identity's contacts only. Never route by a session or
  "active" identity, never fall back to `default`'s key or endpoint for an
  anonymous request (fail instead), never send photo or presence to a contact
  of the anonymous identity (`peer_sees`), and give every new request aimed
  at a contact a `routed_identity` arm; a target both identities know is
  refused, never guessed. A group is one identity. Each endpoint serves only
  its own blobs, the health probe stays off the anonymous one, and state
  sync, queued resends and duplicate tracking stay per identity. iOS call
  media rides the call's identity's endpoint (`media_call_set_identity`,
  fixed at first use). Tests:
  `the_anonymous_card_starts_its_endpoint_and_names_nothing_else`,
  `messages_to_an_anonymous_contact_leave_as_the_anonymous_identity`,
  `requests_act_as_the_contacts_identity`,
  `a_contact_of_one_identity_is_a_stranger_to_the_other`,
  `the_anonymous_identitys_contacts_see_no_photo_or_presence`,
  `access_tickets_mint_under_the_identitys_own_key_or_fail`,
  `the_anonymous_card_link_carries_nothing_of_the_named_identity`,
  `a_doorbell_to_an_anonymous_contact_rings_as_the_anonymous_identity`,
  `groups_refuse_members_that_know_a_different_you`,
  `an_endpoint_serves_only_its_own_blobs`,
  `synced_events_stay_with_their_identity`,
  `duplicate_message_is_idempotent_and_conflicting_retry_is_rejected`,
  `live_call_rides_the_in_process_identity_endpoint` and
  `a_call_identity_is_fixed_by_its_first_use` (iroh-c-ffi), and
  `direct_paths_are_per_identity` (`--features relay-gate`).
- **Inbound streams are bounded before anyone is authorized.** A message or
  sync batch is authorized only after its frame is read, and anyone who knows
  an endpoint id can connect, so reading is bounded for everyone
  (`InboundLimits` in idfon-core's transport, `serve_sync` in idfon-daemon):
  8 message streams served at once per connection, 2 on a stranger's (more
  wait unaccepted, so an outbox flush still goes through), and frames in
  flight per endpoint in separate lanes: 64 from contacts and own devices, 32
  from people known from groups only, 16 from everyone else, someone blocked
  included (`KnownRemotes`, which every save refreshes). One shared pool let
  a stranger's one-byte streams hold every slot while contacts' messages
  timed out behind them; one contact did the same to the others until each
  known remote got a share of 8, and a share per remote does not hold for a
  group, whose members can add free keys. 10 s for a stream to deliver
  its frame or the connection closes, no unidirectional streams; sync
  serves one batch per connection, 8 connections at once. The answer is
  bounded too: the peer decides when it can be written, so the frame slot is
  given back before it goes out and it has the same 10 s (streams that took
  no answer held every slot). A message or file connection that opens a
  unidirectional stream is closed (`next_bi_stream`): the handshake has
  already granted a hundred, and unread they hold a megabyte each. The file
  provider reads requests under the same bounds (`blob_serve::Reading`: 8 per
  remote over all its connections, 64 known, 16 strangers, only while they
  are read): one that has its turn and says nothing for 10 s ends the
  connection, one that waited 10 s for its turn ends alone, or it would take
  the downloads beside it. The health probe answers only the peers of the
  call health follows, 4 at once, 10 s to ask and 10 s to take it. A new
  stream-reading handler needs the same three bounds (time, per
  connection, overall) and must not let strangers take contacts' share.
  Tests: `a_connection_is_served_a_few_message_streams_at_a_time`,
  `message_frames_in_flight_are_bounded_across_connections`,
  `strangers_cannot_hold_up_a_known_remotes_messages`,
  `no_known_remote_holds_up_a_contacts_messages`,
  `saving_fills_the_known_lane_with_contacts_only`,
  `a_stalled_message_stream_closes_the_connection`,
  `a_sender_that_takes_no_answer_holds_no_frame_slot`,
  `a_silent_sync_connection_is_closed`,
  `a_unidirectional_stream_closes_a_message_connection`,
  `requests_that_never_arrive_hold_up_no_contact`,
  `a_request_that_waits_too_long_for_its_turn_ends_alone`,
  `probes_that_never_ask_are_closed`, `only_the_far_end_reads_a_calls_health`.
- **A stranger's connection holds little, and only so many stay open**
  (`strangers.rs` in idfon-core, on endpoints `TransportManager` binds). A
  handshake grants anyone a hundred streams each way of a megabyte and more,
  and lowering the number later takes none back, so inbound connections
  start with a small window for all their streams together (2 MB) and
  `Strangers::meet` widens it for contacts and own devices (8 MB; not on a
  protocol that only answers requests, `Reach::Requests`, and not for group
  members) and lifts it for call media. A gated
  endpoint (`relay-gate`) has the small window in its own config instead,
  because `Incoming::accept_with` would drop the gate, and `DirectGateHook`
  lifts it for what we dial. Past 32 strangers' connections on one protocol
  (messages, files, gossip) the oldest closes, never the newest; one known
  remote has 8 of its own there, 32 for files; a silent
  stranger's message gives its frame slot to the next one after a second;
  sync takes only the identity's own devices (`syncs_with`). A new side
  channel is `add_limited_side_channel` unless it carries call media, never
  limited (`Reach`). Tests: `a_strangers_connection_holds_little_memory` (run
  it with `--features relay-gate` too, and on every iroh or noq pin move),
  `the_oldest_strangers_connection_makes_room`,
  `a_known_remotes_connections_are_bounded_too`,
  `a_newcomers_message_takes_a_silent_strangers_place`,
  `strangers_take_no_place_in_sync`.
- **A side channel's guard ends only its own registration**
  (`SideChannelGuard`). An ALPN can be registered again before the older
  guard drops, and removing whatever was there closed every later inbound
  connection (calls, files, MCP) for the rest of the run. Test:
  `a_side_channel_guard_removes_only_its_own_registration`.
- **What a received message stores is bounded.** A frame allows a megabyte
  and only a stranger's text was capped: ids rode into held requests,
  operations, the duplicate table, every event and the log as sent.
  `message.receive` refuses, before it logs or stores anything, a message
  whose `message_id`, `idempotency_key`, `conversation`, sender ids, `trace`,
  `telemetry` or `group_digest` is over 512 bytes (`oversized_field`), for
  contacts too; a stranger's whole message is held only up to 16 KiB as JSON.
  A new envelope field that is stored or logged joins `oversized_field`. The
  sums are bounded too: the event log by 32 MiB as well as by 1000 events
  (`EventLog::trim`), a group call member's ticket and address by 4 KiB each
  (everyone in the call is in each roster event), and what strangers leave is
  kept a row per request, not in the `state` row that nearly every save
  writes. Tests: `oversized_message_ids_are_refused_for_everyone`,
  `a_strangers_whole_message_is_capped`, `contact_request_bounds_hold`,
  `a_log_of_large_events_is_bounded`,
  `controls_roundtrip_and_ignore_one_to_one_invites`.
- **A group member can't leave the others a group they can't change.** Every
  change, taking someone out and leaving included, sends the whole state, so
  a merge that made it larger than a message ended them all.
  `GroupState::merge` keeps the people under `MAX_PEOPLE_BYTES`, with room
  left for the largest photo, name, details, policies and later facts, and
  ids and photos are measured as JSON writes them, escapes included. At that
  bound people who are out give up their cards for those who come. What a
  state makes this device do is bounded as well: 4096 people known from
  groups only (`MAX_GROUP_PEERS`), and the states waiting for people who are
  offline: 4 MiB a group (`MAX_WAITING_GROUP_BYTES`; one group must not
  spend the others' share), 32 MiB in all. Past either, news is not kept
  (the digests bring it later), but an added person's invite, "you are out"
  and a leaving are, cut short: only this device may bring them
  (`Wait::Always`). Tests: `a_copy_can_always_be_sent`,
  `who_is_out_leaves_their_room_to_others` (idfon-core),
  `groups_with_a_hostile_member`,
  `people_known_from_groups_only_are_bounded`,
  `states_waiting_for_people_who_are_offline_are_bounded`.
- **A card can't leave a store that does not load.** The store is JSON, read
  back only up to 128 levels deep, and an agent's card brings its own
  `server/discover` answer, of any shape: one nested deep enough was saved and
  the next start failed. `parse_contact_ticket` leaves that answer out past
  64 levels or 64 KiB, and `peer.add` refuses a contact over 32 KiB, which
  every contact list would carry. JSON of a peer's own shape that is stored
  needs both bounds. Tests: `a_card_is_kept_within_bounds`, and the stress
  tests in `crates/idfon-daemon/src/tests/stress.rs`, which load the store
  again after any message, card, gossip or sync.
- **The gateway's accept loop never ends and is bounded.** `idfon-gateway`
  serves the public edge (security review M11): an accept error (`EMFILE`)
  is logged and retried, never the end of the loop; a TLS handshake has 10 s;
  at most 4096 connections are served at once, 1024 more wait, the rest are
  refused. One public address (`public_source`: an IPv4 address or an IPv6
  /64) holds at most 512 of them, and 64 places are kept for this machine, so
  its health probe is always answered. A client that acknowledges nothing for
  120 s while an answer waits to be written is dropped (`Moving`): progress
  counts, never total time, so a slow download goes on. A server awaits
  `GatewayHandle::stopped()` and exits if it ever resolves. Tests:
  `an_accept_error_does_not_end_the_accept_loop`,
  `a_stalled_tls_handshake_is_dropped`,
  `connections_past_the_cap_wait_for_a_slot`,
  `an_address_with_its_share_is_refused_and_others_are_served`,
  `a_full_server_answers_its_own_machine`,
  `a_client_that_stops_reading_is_dropped_and_a_slow_one_is_not`,
  `an_answer_that_is_long_in_coming_is_not_a_stall`,
  `stopped_reports_the_end_of_the_accept_loop`.
- **A public gateway's answers are bounded together.** The gateway collects a
  peer's answer whole before sending it, so slow readers of large answers
  could use up its memory. A server for the public sets
  `IrohBackend::with_held_limit(bytes)`: each answer counts from its first
  byte until it is written, and past the limit a request is answered 503
  with `Retry-After`. Test:
  `answers_past_the_held_limit_are_busy_until_one_is_sent`.
- **A call peer's marks are bounded before the app sees them.** The `ink`
  track (docs/ink.md) rides the call broadcast, so only call members read
  it, and every value from a peer passes `ink::clean`: at most 64 KiB before
  parsing, 48 strokes, 512 points each, 2048 in all, a tool name of 1–32
  bytes, coordinates within the scale, colors within the palette, a screen
  size within 8192 points. Don't
  let a value reach `media_ink_peers` unchecked or raise a bound past what
  a phone draws at 60 Hz. Tests: `a_value_keeps_only_strokes_within_bounds`,
  `too_many_strokes_or_points_lose_the_earliest`,
  `marks_reach_a_listener_of_the_call`.
- **A call peer's camera word is one of three before the app sees it.**
  The `camera` track (`crates/iroh-c-ffi/src/camera.rs`) rides the call
  broadcast, so only call members read it, and every value from a peer is
  refused past 64 bytes before parsing and passes `camera::clean`: exactly
  `on`, `off` or `paused`, anything else reads as unknown (no watch). Don't
  widen the value into free text or let it name anything the app acts on
  beyond showing a tile. Tests: `a_peers_camera_state_is_one_of_three_words`,
  `the_reader_refuses_a_value_past_the_bound`,
  `a_members_camera_reaches_a_listener_of_the_call`.
- **A call peer's delay report is bounded before it is unpacked.** The
  `forward` track (`crates/iroh-c-ffi/src/forward.rs`) is compressed JSON
  from the peer: without a limit a few kilobytes unpack to gigabytes. The
  reader refuses a value past 16 KiB. Every reader of a peer's track sets
  `max_size`; the library's default is none. Test:
  `a_delay_report_past_the_bound_is_refused`.
- **No call member's sound can silence the others.** A catalog may name
  `pcm`, whose floats arrive as the peer wrote them, and members are summed
  under one limiter: a NaN or a huge sample took its gain, and everyone's
  voice, with it. Every sample passes `mixer::playable` first (0 for one
  that is not finite, at most 2.0). Never add a member's audio up before it.
  Test: `a_members_bad_samples_do_not_silence_the_others`.
- **A call member's sound is opened only at a rate a call has.** The rate and
  channels are the member's word: at 1 Hz one packet became 48,000 times its
  size, enough to end the app. `media::audio_renditions` and the daemon's
  listener take 8–192 kHz and 1–8 channels (`seam::opens_audio`). Test:
  `audio_at_a_rate_no_call_has_is_not_opened`.
- **A call peer's picture is shown only up to 1920 pixels a side.** Its size
  is the peer's word: an 8K rendition costs over 100 MB a frame here, which
  takes the app, and the call's sound, down. `video::ladder` leaves out a rung
  whose catalog size is larger, and `play` drops a decoded frame that is.
  Our apps send at most 720x1280 (a shared screen too). Tests:
  `a_picture_too_large_is_not_watched`,
  `a_watch_waiting_for_the_camera_survives_the_broadcasts_end` (a larger rung
  is offered and not shown).
- **Only a swap token this identity minted adds a stranger, once.** A
  message from someone who isn't a contact becomes a contact without a
  request only through `admit_by_swap` (swaps.rs): the token must be one the
  receiving identity minted (its own list, by hash), unused and unexpired;
  it is used up; only the message's signer is added; only when the
  transport's `remote_endpoint_addr` parses to the endpoint the message
  claims (room gossip carries raw JSON, so `gossip_receive_request` drops
  that param); never for a blocked sender. Never add a stranger from any
  other envelope field or param a relayer can write, accept a token another
  identity minted, or keep a token after it is brought back. Tests:
  `a_swap_token_adds_the_person_who_brings_it_back_once`,
  `a_swap_needs_the_senders_own_connection_and_settles_what_waited`.
- **A contact's endpoints come only from its signed device set.** An
  identity key signs; it never runs an endpoint. Each device has its own
  endpoint key (`endpoint-<identity>.key`, never copied), and the identity
  key signs the list of them (`idfon_core::devices`, docs/multi-device.md
  §5). A card or `peer.add`/`peer.update`/`peer.device.*` naming an endpoint
  no set of the contact's account names is refused (`devices::settle_local`,
  `endpoint_signed`); without any set, only the account key itself is an
  endpoint (a single-key node), and never again once a set is seen. A direct
  message is taken only from an endpoint the signer's newest set names
  (`devices::vouches` on the transport's `remote_endpoint_id`, which
  `gossip_receive_request` drops); a newer verified set moves the contact
  (`devices::adopt`), an older one changes nothing. Without this a forged
  card (Ana's account, Mallory's endpoint) sends Ana's messages to Mallory,
  and a signed message replays from any endpoint. Tests:
  `a_card_naming_an_endpoint_its_account_did_not_sign_is_refused`,
  `a_contact_speaks_only_from_the_devices_its_key_signed`,
  `every_identity_runs_its_own_endpoint_key_and_signs_it`,
  `a_moved_device_is_announced_and_taken_in_silently` (the move's
  `IDFON-DEVICES/1` is consumed by the daemon, never shown or held as a
  contact request).
- **A signed set or card says what its signer claims, no more.** A set can
  name anyone's key, and nothing signs a card's address. So a contact is
  looked up only through `contacts.rs` (idfon-daemon): an account id or its
  handle beats everything, then names and aliases, then endpoints; never
  search `peers` for the first that matches in any way. An endpoint that is
  another contact's identity key (it has signed a set) or one of yours is
  left out of the record that claims it (`devices::leave_out_identity_keys`);
  a contact with no set keeps its id as its endpoint (agents, the edge). An
  address is used only for the endpoint it names (`devices::check_addresses`,
  `address_for`). Without these, a contact whose set named someone's account
  id, or a card with your friend's signed set and another address, took their
  messages. Tests: `a_contact_cannot_claim_another_contacts_id_as_her_endpoint`,
  `a_device_set_naming_another_identitys_key_does_not_use_it`,
  `a_contact_whose_id_is_its_endpoint_keeps_it`,
  `a_card_with_another_endpoints_address_is_refused`,
  `an_id_names_its_own_contact_whatever_others_claim`,
  `an_id_known_to_another_identity_is_not_a_claimants`.
- **A grant is asked of every contact its endpoint belongs to.** Two contacts
  may hold one device; the first match's grants answered for both, so who was
  added first decided access (`endpoint_holds_grant`). Test:
  `a_grant_counts_for_any_contact_the_endpoint_belongs_to`.
- **A stranger's first message is held only as text.** An envelope anywhere in
  it refuses it (`has_envelope`), or "hi" with a card below waits as a request
  and opens as the card once accepted. Only the trailers our senders add below
  a first line pass (`REQUEST_TRAILERS`: name, mentions, link preview), and
  they excuse nothing after them. Test:
  `a_first_message_is_held_with_its_name_mentions_and_link_preview`.
- **A card never changes your own devices without your key.** `peer.add`
  refuses someone else's card that points at this device (it was paired as
  one of your identities and replaced the record of your linked devices) and
  a card with your account id on a device your account didn't sign for (your
  next set would have told every contact it is yours). Test:
  `a_card_pointing_at_this_device_is_refused_and_keeps_your_devices`.
- **What a ticket grants ends with the ticket.** Presenting a capability
  ticket in a message makes grants (`grant_from_ticket`), and the holder
  chooses when to present it, so a grant never gives more than the ticket: it
  carries the ticket's expiry and `ticket_id`, `access.ticket.revoke` drops
  it, and a `resource.read` limited to a path makes none (a grant has no
  path, and would let its holder sign tickets for any). Never make a grant
  from a ticket without its end. Tests:
  `a_grant_from_a_ticket_ends_with_the_ticket`,
  `a_ticket_extends_only_the_grant_a_ticket_made`,
  `revoking_a_ticket_takes_back_what_it_granted`,
  `a_ticket_for_one_path_makes_no_resource_grant`.
- **A `/fs` ticket ends with what its holder may read.** `ticket_authorizes`
  refuses a revoked ticket, one for a conversation, and one whose holder had
  `resource.read` revoked; a path scope holds after links are resolved
  (`within_scope`). `access.revoke` of `message.receive` beats every ticket its
  subject holds (`revoked_here`), one never shown too. It stays a bearer ticket: an edge presents it
  for its reader from its own endpoint, so the subject is never compared with
  the caller's. Tests:
  `a_ticket_works_through_an_edge_until_its_holder_is_revoked`,
  `a_link_does_not_lead_out_of_a_tickets_folder`,
  `revoking_a_ticket_takes_back_what_it_granted`.
- **What the owner revoked stays revoked.** `access.revoke` (`access.rs`)
  leaves an unscoped revoked grant even where none was held: without it, a
  ticket not used yet still let its holder in, and the next change of a group
  gave its member the right back. Whatever makes a grant by itself (a ticket,
  a group, a first message) must look for that mark; only the owner's
  `access.grant` or accept goes past it. Tests:
  `revoking_beats_a_ticket_not_used_yet`,
  `a_group_change_does_not_undo_a_revoke_of_someone_known_from_it`,
  `marking_does_not_undo_a_revoke`.
- **A saved token goes only to the configured edge.** `file.publish` takes a
  `url`; the saved upload tokens are attached only when it has the configured
  edge's scheme, host and port, and nothing is uploaded over plain http
  except to this machine. Tests:
  `the_saved_upload_token_is_for_the_configured_edge`.
- **A peer's MCP session is bounded and sees no credentials.** The command
  gets an allow-listed environment (`idfon_config::passes_to_commands`), 4
  sessions a peer and 16 in all, 10 s to open its stream, and ends within 2 s
  of its grant. `idfon-mcp serve`, open to whoever has its ticket, serves 16
  too. Tests: `a_peer_holds_only_so_many_sessions`,
  `sessions_past_the_bound_are_refused_until_one_ends`,
  `a_served_command_sees_no_credentials`,
  `a_served_command_gets_settings_but_no_credentials`.
- **Nothing in a shared directory is trusted by its name.** Anyone can make
  `/tmp/idfon` first. The daemon refuses a socket directory in a
  world-writable place that isn't its user's own (`own_socket_dir`), clients
  refuse a socket another user owns (`check_socket_owner`), the data
  directory is 0700, voice commands' files go in a new private directory, and
  nothing is ever imported from `/tmp`. Tests:
  `a_socket_dir_in_a_shared_place_is_ours_alone`,
  `a_socket_another_user_owns_is_not_ours`,
  `a_data_dir_keeps_everyone_else_out`,
  `a_commands_files_are_private_and_go_away`.
- **A model pack's manifest is untrusted.** `pack.json` is unsigned: every
  path must be a plain relative name, every hash 64 hex digits, sizes bounded
  (`LiquidModelStore.Manifest.check`). Test:
  `testAManifestCannotReachOutsideThePack`.
- **Room gossip carries only messages signed for that room.** A message's
  signature names its sender but not its recipient. Over a direct connection
  the sender's endpoint is checked (`devices::vouches`); gossip has no such
  connection, so `gossip_receive_request` drops a message whose signed
  `conversation` isn't the topic's room. Without this a member passes on what
  a contact sent them 1:1, a call invite included, as if that contact had
  sent it to everyone. A group call's controls are refused over gossip as
  well: anyone on the topic could replay an old one ("left", "joined") under
  its real signature. Tests:
  `room_gossip_takes_only_messages_signed_for_the_room`,
  `chat_messages_and_call_controls_go_to_each_member`.
- **Out of the group is out of its call.** A member taken out of a room leaves
  its call's roster at once, and this device leaves the call of a room it
  leaves; before, the person removed kept hearing the call. Test:
  `out_of_the_group_is_out_of_its_call`.
- **No member can keep cutting a group call.** Two sessions that meet move to
  the smaller `call_id`, which cuts the sound and has everyone announce
  again, so a member naming ever smaller ids did that for ever: one sender
  gets `MAX_MOVES` per 5 min and is then ignored without an answer. An id over
  256 bytes is not read: every member repeats it. The calls'
  time is `CallClock` (room_calls.rs), never the wall clock, which someone
  can set: that expired every member at once, or stopped this side's
  refreshes. Tests: `a_member_cannot_keep_moving_the_call`,
  `setting_the_clock_neither_expires_a_call_nor_stops_its_refreshes`.
- **"Done already" is answered only once it is saved.** A failed save leaves
  its change in memory, so the retry finds it there. Answered "duplicate", a
  sender dropped a message a restart then lost here, and a revoked grant came
  back. A handler that answers without saving calls `Store::save_unsaved`
  first, or is in `ANSWERED_WITHOUT_SAVING`; time-bound call signals never
  wait for a save. Test:
  `a_retry_is_not_answered_as_done_while_the_state_is_unsaved`.
- **The relay enrollment revokes only entries it made.** `relay_admitted`
  (relay_auth.rs) holds what this daemon created at the relay, never an entry
  it found there: an agent's, made by hand for years, went away with the
  contact. Without the relay's list a pass changes nothing. A change to the
  known remotes wakes it, so no path that adds an endpoint needs its own
  call. Tests: `only_entries_this_daemon_made_are_revoked`,
  `nothing_changes_at_the_relay_without_its_list`,
  `people_and_devices_that_come_in_a_message_wake_the_enrollment`.
- **A failed start or accept does not outlast its cause.** An identity whose
  endpoint did not start is tried again until it runs (`start_identities`),
  and running out of descriptors for a moment does not end the daemon with
  its calls (`next_client`). Tests:
  `an_identity_that_did_not_start_is_tried_again`,
  `running_out_of_descriptors_does_not_end_the_daemon`.
- **A group's members are what its state says, on every device.** A group
  (`r_` + 32 hex) has one state (`idfon_core::group`, daemon `groups.rs`)
  that every member merges the same way, so two changes at once end the same
  everywhere. The daemon asks it who may write: someone out is refused for
  good, someone not named yet is told to try again, and a state is believed
  only from a member (or, for a device that holds nothing, from a contact or
  an expected inviter that lists it). Turning out and losing the group's
  grants and queued chat are one save, and a restart puts them in step. The
  group's id is in every link to it, so writing "into" a group shows a
  non-member nothing; made-up people never push out a real one; a group this
  device is out of is made again only from a member's newer state. Open rooms
  get none of this. Tests: `copies_end_equal_whatever_the_order_repeats_and_losses`,
  `out_of_a_group_is_out_of_its_chat`, `only_a_member_writes_in_a_group`,
  `two_renames_at_once_end_the_same_everywhere`,
  `someone_just_added_is_asked_to_try_again_and_one_taken_out_is_refused_for_good`,
  `after_a_restart_the_facts_the_grants_and_the_sends_agree`,
  `an_open_room_gets_no_membership_gate`,
  `knowing_a_groups_id_shows_nobody_who_is_in_it`,
  `whoever_is_out_and_still_writes_is_told_so`,
  `past_the_cap_nobody_held_is_dropped`,
  `a_group_that_is_gone_is_not_made_again_from_an_old_copy`,
  `one_person_adds_you_to_a_bounded_number_of_groups`,
  `marking_does_not_undo_a_revoke`.
- **A private nickname never leaves the device.** `Peer.name` is not written
  into a group's state (create, add, seeding), and the `names` of room events
  are not synced to other devices. Tests:
  `a_private_nickname_never_enters_a_group_state`,
  `a_large_merge_makes_bounded_events_and_names_stay_on_the_device`.
- **A block holds in the daemon.** One list for every identity: a blocked
  contact's messages are taken and dropped, nothing 1:1 goes to them, and in
  a group call they are off the roster at once. A blocked stranger makes no
  request and gets the answers any stranger gets, so neither can tell. Only
  the owner adding someone ends a block of theirs, not a group they turn up
  in. Tests:
  `a_blocked_stranger_makes_no_request`,
  `a_blocked_person_added_to_a_group_stays_blocked`,
  `adding_someone_ends_their_block`,
  `a_blocked_contact_is_not_heard_and_not_written_to`,
  `a_blocked_member_is_not_in_the_group_call`,
  `a_block_during_a_call_takes_them_off_the_roster_at_once`.
- **Nothing a group sends can loop or grow without end.** Healing answers
  are limited per sender and group (once a minute, once an hour for the same
  pair of digests), a ticket goes only to its issuer, and only the newest state
  waits for someone offline. Tests: `copies_that_cannot_agree_go_quiet`,
  `a_ticket_goes_only_on_the_envelope_to_its_issuer`,
  `only_the_newest_state_waits_and_one_too_large_changes_nothing`.
- **Every remote-reachable handler checks who is asking.** A new ALPN, side
  channel, envelope or RPC reachable from a peer states its attacker (stranger,
  contact, ticket holder) and its authorization next to the code, keys that
  check on the authenticated QUIC remote id (not a field in the payload), and
  ships with a test that a non-authorized peer is refused.

## Carried state

State that outlives what made it (a static, a singleton's field, a saved
value, a queue, a memo kept past a call, a ring, a run or a build) says what
it belongs to and what ends it, in a `// carried-state: scope=…, ends=…`
comment; `pnpm carried-state` checks every site (`pnpm lint` and CI run
it). A saved value that steers a decision is a memo (`idfon_core::memo`,
IdfonShared `MemoSlot`): versioned, dated in wall-clock time (`Instant`
stops while a phone sleeps) and expiring; a change to what it means, or a
fix to how it is written, bumps its version. Unknown is not fresh. Code
that finds itself stuck restores the function by itself (there is no
support desk), and a fix to a writer also heals the values the bug already
wrote. `docs/carried-state.md` has the rule and why.

## Regression zones

Code that broke before in ways tests did not catch carries a
`WARNING: Regression Zone` comment saying what broke and how to check it.
Before changing code near one, read the comment, `grep -rn "Regression Zone"`
the crate, and run the check it names before and after the change. When a fix
lands for a regression that tests could not have caught, mark the spot the
same way.

- Incoming video (`iroh-c-ffi/src/video.rs`, `idfon-adapt/src/video_rung.rs`,
  `iroh-c-ffi/src/av.rs`): frame rate, rung choice, the lip-sync gate, and
  the camera-off clear. Check: the model simulator first (`cargo run -p
  idfon-adapt --features sim --example sim -- harness 64` and `links 32`,
  before and after), then `scripts/video-pair.sh` (direct, `--cap`,
  `--burst`), several runs each: audio starvation per call varies by 55–100%
  of its mean, so a few harness runs confirm a change but cannot rank one.
  For real bottlenecks, loss and handovers, `scripts/patchbay/video-call.sh`
  (a Linux VM; OpenH264, not VideoToolbox).
- Audio decoder wait (`iroh-c-ffi/src/media.rs` `DecodeWait`): how long a
  lost audio packet holds back the rest before it is rebuilt. Waiting past
  playout on a long round trip runs it dry on every loss; giving up early on
  a short one lets playout's target decay below the link's outages. Check:
  patchbay `weak-4g`, `slow-3g` and `congested-cellular` with
  `--jitter-ms 0`, several runs before and after (the simulator misses the
  second effect).
- Audio rendition switch (`iroh-c-ffi/src/media.rs` `open_beside`): the
  playing track is read on until the next one has reached it. Awaiting the
  next one in the read loop cut the talker off for up to 1 s at each try;
  what the listener heard is cut from the new track, once. Check:
  `the_old_track_plays_on_while_the_next_one_opens`,
  `a_cut_over_plays_nothing_twice`,
  `a_track_that_ends_mid_switch_hands_over_to_the_next_one` and
  `audio_renditions_switch_mid_call_without_a_gap`.
- Dead-link test of a listen leg (`iroh-c-ffi/src/media.rs` `link_dead`):
  only a closed connection, or one with no open path, is dead. Reading the
  path selection there ended live attempts during declared pauses (a real
  call lost 3 s of audio, 2026-12-11). Check:
  `a_closed_selected_path_is_not_a_dead_link`, and in a device call's log no
  `subscribe stalled … no_path=true` with `open_paths=Some(n)`, n > 0.
- Playout catch-up (`idfon-media/src/seam.rs` `CatchUp`): a queue that
  stands over the jitter target after a stall's burst skips quiet chunks
  back to it. Skipping too eagerly cuts the jitter buffer a link needs (or
  speech, if `QUIET_PEAK` rises); not at all, and delay stood at up to
  400 ms until the talker paused (a real call, 2026-12-17). Check:
  `a_standing_queue_skips_quiet_audio_back_to_the_target`,
  `loud_audio_is_never_skipped`, and on a device call's record a
  `caught_up_ms` that stays small on a clean call.
- Selected path of a connection (our iroh fork, `ConnectionState::data_path`;
  the fork notes in `Cargo.toml`): a connection that lacks the remote's
  selected path still selects its best open path and sends on it. Upstream a
  server whose client kept another path has none, so iroh-live's link
  samples, the video rate and the call record go blind, and noq sends on
  every path, the relay's included (a phone's record repeated one sample for
  the first 18 s of a call, 2026-12-11). Check: iroh's
  `accepted_connection_selects_the_dialers_path`, and on both phones of a
  device call, a per-call record `timeline` that is not one repeated sample.
- Outgoing video rate (`idfon-adapt/src/video_rate.rs`, driven by
  `iroh-c-ffi/src/video_rate.rs`): the queue and loss thresholds that set a
  1:1 call's video bitrate. Check: the same simulator and
  `scripts/video-pair.sh` runs, before and after; compare audio starvations
  first. Then `scripts/patchbay/video-call.sh check` paired against the base
  build (`build-arm`; `docs/media-adaptation.md` item 24): it checks the
  heuristics' contracts over real iroh connections in the lab, which unit
  tests and the simulator can't (a phone's video stayed under 400 kbps on
  cellular, 2026-12-12). `check --cells cell` runs the same over recorded
  5G phone links (`video-call.sh cell-setup` once).
- Lockfiles (`Cargo.lock` here and in idfon-sdk): crates with unmangled
  assembly symbols must resolve to one version. Two kodecs-h264 versions
  linked on Apple silicon but failed x86_64 Linux links with duplicate AVX2
  symbols (the demo agent, 2026-12-11). Check: `scripts/check-lock.sh`
  (lint runs it), and after a dependency bump an x86_64 Linux build.

## Checks

- **Verify before retrying.** For network, device, or model checks, keep the returned operation ID and inspect that operation and its events before sending again. Reusing an idempotency key returns the existing operation; it does not re-run it. A new key creates a new request and may create another model turn.
- **MAST repeat/contradiction warning.** Stop and reconcile the latest tool result with the current process/config state before taking another action. Do not repeat the last command; state what evidence changed or switch to a read-only check.

- **A new parser of remote input gets a stress test** (`crates/idfon-stress`):
  changed copies of valid samples, a fraction of a second in the suite, longer
  with `IDFON_STRESS_SECS`.
- Rebuild scope: `docs/build.md` maps a change to the subprojects that must be
  rebuilt. When you change something shared, say which subprojects to rebuild.
- **Debugging calls/wakes/push: ask, don't grep.** Before any device-log
  archaeology (`devicectl` pulls, sysdiagnose, timestamp reconstruction), query
  the diagnostics the apps already report: `wake.trace` (one call's timeline:
  registration → ring → push → report → answer → media) and `diag.tail` via
  `idfon-mcp`; raw views at `<data-dir>/diag/`; edge health at `/_push/health`.
  See `docs/mcp-control.md` + `docs/diag.md`. (2026-11-10: hours were lost
  reconstructing from USB logs what the app was already reporting.)
- **`rung=0` is an edge problem until proven otherwise** — for a call whose
  ring score should ring or notify (person calls: 80; see `docs/protocol.md`
  "Ring score"). Below the callee's notify threshold, `rung=0` is correct
  (silent). When the caller's app logs `register → 200` and
  `ring → 200 rung=0` for a call that should have pushed, the edge found no
  token or **every APNs send failed** — the apps cannot see which. Read the droplet's
  edge log (`docker compose logs idfon-edge | grep -E 'idfon.edge.push|apns'`
  in `/srv/idfon-edge`; find the droplet with `doctl compute droplet list`)
  before touching app code. `403 InvalidProviderToken` = wrong
  `--push-apns-key-id` for `edge.apns.p8` (C26, regressed as C28). Compose
  refuses to start without the id; never reintroduce a default, and run
  `idfon-edge/docs/edge-deploy-checklist.md` §C step 4 after any edge change.
- **No identifiers in public artifacts.** This directory is public, commit
  messages included, as is idfon-sdk; the apps, idfon-edge, idfon-site, the
  product docs and the archive are private. Keep APNs key ids, push tokens,
  peer/endpoint ids, call UUIDs, droplet IPs and SSH key names out of
  commits, issues and docs. Use placeholders
  (`<key-id>`, `<peer>`) and local files (`~/.idfon/edge.apns.keyid`).
- **Privacy posture lives in `README.md` ("Privacy").** Keep any new surface
  consistent with it: content end-to-end between the parties, the edge holds
  wake tokens + brief invites only, APNs payloads are identifiers-only,
  diagnostics are markers to a user-configured monitor, and control surfaces
  are tier-approved over iroh. If a change would add a new party to the table,
  update that table first.
- Tests listen on 127.0.0.1 only: `.cargo/config.toml` sets
  `IDFON_TEST_LOOPBACK` for everything cargo runs (idfon-sdk and idfon-edge
  too), and `tls::builder()` obeys it. Otherwise macOS asks about every new
  test binary. Clippy refuses `iroh::Endpoint::builder`; a test that needs
  plain iroh wraps it in `relay::loopback_only`.
- Rust: `cargo test -p <crate>`, `cargo check --workspace --all-targets`, and
  `pnpm lint` (`pnpm carried-state`, `pnpm fmt --check`, then `cargo clippy
  --workspace --all-targets -- -D warnings`; `pnpm test` runs it first). Fix a clippy warning rather than
  allowing it; a targeted `#[allow(..., reason = "...")]` only where the fix is
  worse.
- `pnpm clean` (`scripts/cargo-gc.py`, `-n` for a dry run) deletes stale cargo
  units: copies a newer build of the same config
  superseded (once 2 days old), configs unbuilt for 30 days, and incremental
  sessions idle for 2 days. It skips while a cargo build holds the target dir
  and touches only cargo's profile dirs. `pnpm build` (and idfon-sdk's) runs
  it after a successful build. `pnpm clean:all` is `cargo clean`, which also
  deletes `target/patchbay-video`.
- Run `pnpm fmt` (rustfmt, `rustfmt.toml`, 120 columns) before every commit
  that touches Rust. Bulk reformat commits go in `.git-blame-ignore-revs`;
  run `git config blame.ignoreRevsFile .git-blame-ignore-revs` once per
  checkout. Logs from builds before cbd6575 carry the old line numbers:
  read them against the build's own rev.
- `scripts/mcp-e2e.sh`: the `idfon/mcp/1` wire binding through `idfon-mcp
  serve`/`connect`, no daemon (discover, tools, a relayed version error, a
  subscription, framing). Nothing else runs it; run it after changing
  `idfon-mcp` or the transport's side channels.
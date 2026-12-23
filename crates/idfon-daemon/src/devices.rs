//! Device sets in the daemon (`idfon_core::devices`, docs/multi-device.md
//! §5): this device's endpoint keys, the sets its identities sign, and the
//! sets contacts sign.
//!
//! The rule all of this keeps: **a contact's endpoints come only from the
//! newest device set its account key signed.** A contact with no set is a
//! single-key node (the edge, an agent holder, a build from before the
//! split): its one endpoint is its account key, and once a set from that
//! account has been seen, the account key is never an endpoint again.
//!
//! A set says what its signer claims, not what the endpoints agree to: it can
//! name someone else's key. So a set never decides who a reference means
//! (`contacts.rs`: an account id beats every endpoint), an endpoint that is
//! another contact's identity key is not used ([`leave_out_identity_keys`]),
//! and an address is only ever for the endpoint it is stored with
//! ([`check_addresses`]).

use std::collections::HashSet;
use std::io;
use std::path::Path;

use idfon_core::devices::{next_version, DeviceSet, MAX_DEVICES};
use idfon_core::IdentityKey;
use idfon_protocol::{Identity, Peer, PeerDevice};

/// This device's endpoint key for `identity_id` (`endpoint-<id>.key`) and
/// whether it was just made. A device makes its own when it has none: a new
/// install, a profile carried over by Transfer to New iPhone (which leaves
/// the key behind), an identity from before the split. A file holding the
/// identity key itself (the old fallback) is replaced too: the identity key
/// never runs an endpoint.
pub(crate) fn ensure_endpoint_key(
    data_dir: &Path,
    identity_id: &str,
    account: &IdentityKey,
) -> io::Result<(IdentityKey, bool)> {
    let path = data_dir.join(format!("endpoint-{identity_id}.key"));
    match std::fs::read_to_string(&path) {
        Ok(value) => {
            let key = IdentityKey::decode(value.trim())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid endpoint key"))?;
            if key.peer_id() != account.peer_id() {
                return Ok((key, false));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let key = IdentityKey::generate();
    super::write_key_file(&path, &key.encode())?;
    tracing::info!(target: "idfon.daemon", identity = %identity_id, "made this device's endpoint key");
    Ok((key, true))
}

/// The endpoints `identity` signs as its own: `this_endpoint` first, then
/// the other devices enrolled on its own account (a contact record of its
/// own account id), at most [`MAX_DEVICES`].
pub(crate) fn own_endpoints(peers: &[Peer], identity: &Identity, this_endpoint: &str) -> Vec<String> {
    let account = identity.public_key.as_deref().unwrap_or_default();
    let mut endpoints = vec![this_endpoint.to_ascii_lowercase()];
    let enrolled = peers
        .iter()
        .filter(|peer| peer.identity == identity.id && peer.id == account)
        .flat_map(|peer| {
            peer.endpoint_id
                .iter()
                .chain(peer.devices.iter().map(|device| &device.endpoint_id))
        });
    for endpoint in enrolled {
        let endpoint = endpoint.to_ascii_lowercase();
        if endpoints.len() < MAX_DEVICES && endpoint != account && !endpoints.contains(&endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints
}

/// Signs `identity`'s set again when it doesn't name exactly `endpoints`,
/// at a version past the one it replaces. Returns whether it changed.
pub(crate) fn refresh_own_set(identity: &mut Identity, key: &IdentityKey, endpoints: &[String]) -> bool {
    let current = identity
        .device_set
        .as_deref()
        .and_then(|token| DeviceSet::decode(&key.peer_id(), token).ok());
    if current.as_ref().is_some_and(|set| set.endpoints() == endpoints) {
        return false;
    }
    match DeviceSet::sign(key, next_version(current.map(|set| set.version())), endpoints) {
        Ok(set) => {
            tracing::info!(target: "idfon.daemon", identity = %identity.id, devices = endpoints.len(), version = set.version(), "signed a new device set");
            identity.device_set = Some(set.encode());
            true
        }
        Err(error) => {
            tracing::warn!(target: "idfon.daemon", identity = %identity.id, error = %error, "could not sign the device set");
            false
        }
    }
}

/// The message that tells a contact this identity's devices changed. Its
/// envelope's signed set is the whole news, so it carries nothing else. The
/// receiving daemon takes the set in and drops the message: no event, no
/// chat row, no contact request (agent holders drop it too).
pub(crate) const ANNOUNCEMENT: &str = "IDFON-DEVICES/1";

/// Whether `text` is an [`ANNOUNCEMENT`].
pub(crate) fn is_announcement(text: &str) -> bool {
    text.lines().next().map(str::trim_end) == Some(ANNOUNCEMENT)
}

/// The version of `identity`'s own set.
pub(crate) fn own_version(identity: &Identity) -> Option<u64> {
    let account = identity.public_key.as_deref()?;
    DeviceSet::decode(account, identity.device_set.as_deref()?)
        .ok()
        .map(|set| set.version())
}

/// The version of `identity`'s set its contacts still have to be told,
/// if newer than the one they were.
pub(crate) fn unannounced(identity: &Identity) -> Option<u64> {
    own_version(identity).filter(|version| identity.devices_announced.is_none_or(|told| *version > told))
}

/// The contacts of `identity` to tell about a new set: those this device
/// holds a signed set for, which take sets in. Single-key nodes (agent
/// holders, the edge) and virtual ids keep no set, and its own account's
/// records are its own devices.
pub(crate) fn announce_to(peers: &[Peer], identity: &Identity) -> Vec<String> {
    let own = identity.public_key.as_deref().unwrap_or_default();
    let mut accounts: Vec<String> = peers
        .iter()
        .filter(|peer| peer.identity == identity.id && !peer.id.eq_ignore_ascii_case(own))
        .filter(|peer| is_account_key(&peer.id) && peer_set(peer).is_some())
        .map(|peer| peer.id.clone())
        .collect();
    accounts.sort();
    accounts.dedup();
    accounts
}

/// `peer`'s stored set, verified against its account id.
pub(crate) fn peer_set(peer: &Peer) -> Option<DeviceSet> {
    DeviceSet::decode(&peer.id, peer.device_set.as_deref()?).ok()
}

/// The newest set `account` signed among the stored contact records.
pub(crate) fn stored_set(peers: &[Peer], account: &str) -> Option<DeviceSet> {
    peers
        .iter()
        .filter(|peer| peer.id == account)
        .filter_map(peer_set)
        .max_by_key(DeviceSet::version)
}

/// The newer of two sets of one account.
fn newest(stored: Option<DeviceSet>, incoming: Option<&DeviceSet>) -> Option<DeviceSet> {
    match (stored, incoming) {
        (Some(stored), Some(incoming)) if incoming.version() > stored.version() => Some(incoming.clone()),
        (Some(stored), _) => Some(stored),
        (None, incoming) => incoming.cloned(),
    }
}

/// Whether `endpoint` speaks for `account`: named by the newest of the
/// stored set and `incoming` (a verified set the message brought), or, when
/// there is neither, the account key itself (a single-key node).
pub(crate) fn vouches(peers: &[Peer], account: &str, incoming: Option<&DeviceSet>, endpoint: &str) -> bool {
    match newest(stored_set(peers, account), incoming) {
        Some(set) => set.contains(endpoint),
        None => endpoint.eq_ignore_ascii_case(account),
    }
}

/// Whether `id` is an account key (an Ed25519 public key, as hex). Other
/// ids are virtual (an MCP server's `--account-id`): they sign nothing, so
/// no message can claim to come from them, and their endpoints are whatever
/// the person adding them says.
pub(crate) fn is_account_key(id: &str) -> bool {
    id.len() == 64 && id.parse::<iroh::EndpointId>().is_ok()
}

/// Whether `endpoint` may be one of `peer`'s: a set its account signed
/// names it, or, with no set, it is the account key. Own accounts and
/// virtual ids take any endpoint.
pub(crate) fn endpoint_signed(peers: &[Peer], peer: &Peer, endpoint: &str, own_account: bool) -> bool {
    own_account
        || !is_account_key(&peer.id)
        || match stored_set(peers, &peer.id) {
            Some(set) => set.contains(endpoint),
            None => endpoint.eq_ignore_ascii_case(&peer.id),
        }
}

/// Whether `address` (JSON) can be `endpoint`'s: false only when it is an
/// endpoint address that names another endpoint. The dial goes to the endpoint
/// the address names, whatever it is stored under.
pub(crate) fn address_is_for(endpoint: &str, address: &str) -> bool {
    match (
        endpoint.parse::<iroh::EndpointId>(),
        serde_json::from_str::<iroh::EndpointAddr>(address),
    ) {
        (Ok(endpoint), Ok(address)) => address.id == endpoint,
        _ => true,
    }
}

/// Every address given for `peer` is for the endpoint it is given with. A card
/// carries both and only the endpoint is signed for: Ana's account, Ana's
/// phone and Mallory's address sent Ana's messages to Mallory.
pub(crate) fn check_addresses(peer: &Peer) -> Result<(), String> {
    let primary = peer.endpoint_id.as_deref().zip(peer.endpoint_addr.as_deref());
    let devices = peer
        .devices
        .iter()
        .filter_map(|device| Some((device.endpoint_id.as_str(), device.endpoint_addr.as_deref()?)));
    if primary
        .into_iter()
        .chain(devices)
        .all(|(endpoint, address)| address_is_for(endpoint, address))
    {
        Ok(())
    } else {
        Err("the address is for a different device than the endpoint it comes with; ask them for a new card".into())
    }
}

/// `address` for dialing `endpoint`: as it is, or an id-only address when it
/// names another endpoint (a store from before [`check_addresses`]).
pub(crate) fn address_for(endpoint: &str, address: String) -> String {
    if address_is_for(endpoint, &address) {
        address
    } else {
        id_only_addr(endpoint).unwrap_or(address)
    }
}

/// Whether a card for one of this store's own accounts may bring `endpoint`:
/// the account's key signed for it (the set the card carries, which only a
/// device holding the account key can make, or the one held here). Without
/// this a card with your account id and Mallory's endpoint made her endpoint
/// one of your devices: your next set, signed here, told every contact so.
pub(crate) fn own_endpoint_signed(account: &str, held: Option<&str>, offered: Option<&str>, endpoint: &str) -> bool {
    held.into_iter()
        .chain(offered)
        .filter_map(|token| DeviceSet::decode(account, token).ok())
        .any(|set| set.contains(endpoint))
}

/// Takes out of every contact's record the endpoints that are another
/// identity's key: an account in `own`, or another contact whose key has
/// signed a device set. Such a key signs and never runs an endpoint
/// (`DeviceSet` refuses its own), so a set that names it is naming someone
/// else. The set itself stays: its version still turns older ones away, and
/// refusing it would let anyone who gets a colliding contact added cut its
/// signer off. A contact with no set is left alone, because its account key
/// *is* its endpoint (an agent, the edge) and the same endpoint may honestly
/// be in another record; lookups give it to the account (`contacts.rs`).
/// Records of `own` accounts and virtual ids keep what the person gave them.
/// Returns whether anything changed.
pub(crate) fn leave_out_identity_keys(peers: &mut [Peer], own: &[Identity]) -> bool {
    let own: HashSet<String> = own.iter().filter_map(|identity| identity.public_key.clone()).collect();
    let keys: HashSet<String> = peers
        .iter()
        .filter(|peer| peer.device_set.is_some())
        .map(|peer| peer.id.clone())
        .chain(own.iter().cloned())
        .collect();
    let mut changed = false;
    for peer in peers {
        if own.contains(&peer.id) || !is_account_key(&peer.id) {
            continue;
        }
        let another = |endpoint: &str| endpoint != peer.id && keys.contains(endpoint);
        if peer.devices.iter().any(|device| another(&device.endpoint_id)) {
            peer.devices.retain(|device| !another(&device.endpoint_id));
            changed = true;
        }
        if peer.endpoint_id.as_deref().is_some_and(another) {
            let next = (!peer.devices.is_empty()).then(|| peer.devices.remove(0));
            peer.endpoint_addr = next.as_ref().and_then(|device| device.endpoint_addr.clone());
            peer.endpoint_addr_at = next.as_ref().and_then(|device| device.endpoint_addr_at);
            peer.endpoint_id = next.map(|device| device.endpoint_id);
            changed = true;
        }
    }
    changed
}

/// Settles a contact's endpoints when the person adds or edits it here
/// (`peer.add`, `peer.update`, `peer.device.*`). Every endpoint given must be
/// one a set signed by the contact's account names (`offered`, a card's or
/// the request's, or one already held), or, with no set anywhere, the
/// account key itself. Then the newest set decides the endpoints
/// ([`apply`]). Own accounts (this device signs their sets) and virtual ids
/// are left as given.
pub(crate) fn settle_local(
    peers: &[Peer],
    peer: &mut Peer,
    offered: Option<&str>,
    own_account: bool,
) -> Result<(), String> {
    check_addresses(peer)?;
    if own_account || !is_account_key(&peer.id) {
        return Ok(());
    }
    let offered = offered
        .map(|token| DeviceSet::decode(&peer.id, token).map_err(|error| format!("card's device set: {error}")))
        .transpose()?;
    let stored = stored_set(peers, &peer.id);
    let given = peer
        .endpoint_id
        .iter()
        .chain(peer.devices.iter().map(|device| &device.endpoint_id));
    for endpoint in given {
        let signed = offered.iter().chain(stored.iter()).any(|set| set.contains(endpoint));
        let account_key = offered.is_none() && stored.is_none() && endpoint.eq_ignore_ascii_case(&peer.id);
        if !signed && !account_key {
            return Err(if offered.is_none() && stored.is_none() {
                "card names an endpoint its account did not sign (no device set)".into()
            } else {
                "endpoint is not one of the contact's signed devices".into()
            });
        }
    }
    if let Some(set) = newest(stored, offered.as_ref()) {
        apply(peer, &set, None);
    }
    Ok(())
}

/// Makes `endpoint` the one `peer` is dialed at first. The address stored is
/// the old one's: `endpoint` gets its own if known, else is found by id.
pub(crate) fn move_primary(peer: &mut Peer, endpoint: &str) {
    if peer
        .endpoint_id
        .as_deref()
        .is_some_and(|held| held.eq_ignore_ascii_case(endpoint))
    {
        return;
    }
    let known = peer
        .devices
        .iter()
        .find(|device| device.endpoint_id.eq_ignore_ascii_case(endpoint));
    let (address, at) = known.map_or((None, None), |device| {
        (device.endpoint_addr.clone(), device.endpoint_addr_at)
    });
    peer.endpoint_addr_at = address.as_ref().and(at);
    peer.endpoint_addr = address.or_else(|| id_only_addr(endpoint));
    peer.endpoint_id = Some(endpoint.into());
}

/// Points `peer` at the endpoints `set` names, keeping what it knows of
/// those still named. The primary stays when still named; else `via` (the
/// device that just spoke, with its address) when named; else the set's
/// first, at an id-only address that iroh resolves through the relays.
pub(crate) fn apply(peer: &mut Peer, set: &DeviceSet, via: Option<(&str, Option<&str>)>) {
    peer.device_set = Some(set.encode());
    let mut known: Vec<PeerDevice> = Vec::new();
    if let Some(endpoint_id) = peer.endpoint_id.take() {
        known.push(PeerDevice {
            endpoint_id,
            endpoint_addr: peer.endpoint_addr.take(),
            endpoint_addr_at: peer.endpoint_addr_at.take(),
            label: None,
            device_class: None,
            capabilities: Vec::new(),
        });
    }
    known.append(&mut peer.devices);
    let mut devices: Vec<PeerDevice> = set
        .endpoints()
        .iter()
        .map(|endpoint| {
            known
                .iter()
                .find(|device| device.endpoint_id.eq_ignore_ascii_case(endpoint))
                .cloned()
                .unwrap_or_else(|| PeerDevice {
                    endpoint_id: endpoint.clone(),
                    endpoint_addr: None,
                    endpoint_addr_at: None,
                    label: None,
                    device_class: None,
                    capabilities: Vec::new(),
                })
        })
        .collect();
    if let Some((endpoint, Some(address))) = via {
        if let Some(device) = devices
            .iter_mut()
            .find(|device| device.endpoint_id.eq_ignore_ascii_case(endpoint))
        {
            device.endpoint_addr = Some(address.to_owned());
            device.endpoint_addr_at = Some(crate::now_secs());
        }
    }
    let primary = known
        .first()
        .map(|device| device.endpoint_id.as_str())
        .filter(|endpoint| set.contains(endpoint))
        .or_else(|| {
            via.map(|(endpoint, _)| endpoint)
                .filter(|endpoint| set.contains(endpoint))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| set.endpoints()[0].clone());
    let index = devices
        .iter()
        .position(|device| device.endpoint_id.eq_ignore_ascii_case(&primary))
        .expect("the primary is one of the set's");
    let primary = devices.remove(index);
    peer.endpoint_addr_at = primary.endpoint_addr.as_ref().and(primary.endpoint_addr_at);
    peer.endpoint_addr = primary.endpoint_addr.or_else(|| id_only_addr(&primary.endpoint_id));
    peer.endpoint_id = Some(primary.endpoint_id);
    peer.devices = devices;
}

/// Takes `set` into every record of its account that holds an older one
/// (or none). `via` is the device that brought it. Returns whether any
/// record changed.
pub(crate) fn adopt(peers: &mut [Peer], set: &DeviceSet, via: Option<(&str, Option<&str>)>) -> bool {
    let mut changed = false;
    for peer in peers.iter_mut().filter(|peer| peer.id == set.account_id()) {
        if peer_set(peer).is_some_and(|held| held.version() >= set.version()) {
            continue;
        }
        apply(peer, set, via);
        changed = true;
    }
    changed
}

/// Keeps `held`'s set and devices on `peer`, another device's record of the
/// same contact, unless `peer`'s set is as new: older devices would undo a
/// move the contact has signed since.
pub(crate) fn keep_newer_set(peer: &mut Peer, held: &Peer) {
    let Some(set) = peer_set(held) else { return };
    if peer_set(peer).is_none_or(|theirs| theirs.version() < set.version()) {
        peer.device_set = held.device_set.clone();
        peer.endpoint_id = held.endpoint_id.clone();
        peer.endpoint_addr = held.endpoint_addr.clone();
        peer.endpoint_addr_at = held.endpoint_addr_at;
        peer.devices = held.devices.clone();
    }
}

/// An address naming only `endpoint_id`: iroh finds it through the relays.
fn id_only_addr(endpoint_id: &str) -> Option<String> {
    let id = endpoint_id.parse::<iroh::EndpointId>().ok()?;
    serde_json::to_string(&iroh::EndpointAddr::new(id)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(account: &str) -> Peer {
        Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: account.into(),
            identity: "default".into(),
            name: "Ana".into(),
            endpoint_id: Some(account.into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        }
    }

    fn endpoint() -> String {
        IdentityKey::generate().peer_id()
    }

    #[test]
    fn a_card_must_prove_its_endpoint() {
        let account = IdentityKey::generate();
        let phone = endpoint();
        let set = DeviceSet::sign(&account, 1, std::slice::from_ref(&phone))
            .unwrap()
            .encode();
        let card = |endpoint: &str| {
            let mut ana = peer(&account.peer_id());
            ana.endpoint_id = Some(endpoint.into());
            ana
        };
        let mut ana = card(&phone);
        assert_eq!(settle_local(&[], &mut ana, Some(&set), false), Ok(()));
        assert_eq!(ana.device_set.as_deref(), Some(set.as_str()));
        // Mallory's endpoint under Ana's account: refused, set or no set.
        let mallory_endpoint = endpoint();
        assert!(settle_local(&[], &mut card(&mallory_endpoint), Some(&set), false).is_err());
        assert!(settle_local(&[], &mut card(&mallory_endpoint), None, false).is_err());
        // A set Mallory signed for Ana's account: refused.
        let mallory = IdentityKey::generate();
        let forged = DeviceSet::sign(&mallory, 1, std::slice::from_ref(&mallory_endpoint))
            .unwrap()
            .encode();
        assert!(settle_local(&[], &mut card(&mallory_endpoint), Some(&forged), false).is_err());
        // Ana's endpoint with no set offered: fine once her set is held.
        assert!(settle_local(&[], &mut card(&phone), None, false).is_err());
        assert_eq!(settle_local(&[ana], &mut card(&phone), None, false), Ok(()));
        // A single-key node: its key is its endpoint.
        assert_eq!(settle_local(&[], &mut card(&account.peer_id()), None, false), Ok(()));
        // Own accounts and virtual ids are as given.
        assert_eq!(settle_local(&[], &mut card(&mallory_endpoint), None, true), Ok(()));
        let mut virtual_contact = peer("mcp-agent");
        virtual_contact.endpoint_id = Some(mallory_endpoint);
        assert_eq!(settle_local(&[], &mut virtual_contact, None, false), Ok(()));
    }

    #[test]
    fn a_newer_set_moves_a_contact_to_its_new_phone() {
        let account = IdentityKey::generate();
        let (old, new) = (endpoint(), endpoint());
        let mut ana = peer(&account.peer_id());
        let first = DeviceSet::sign(&account, 10, std::slice::from_ref(&old)).unwrap();
        assert!(adopt(std::slice::from_mut(&mut ana), &first, None));
        assert_eq!(ana.endpoint_id.as_deref(), Some(old.as_str()));
        assert!(ana.endpoint_addr.is_some(), "an id-only address");
        assert!(ana.devices.is_empty());
        let address = serde_json::to_string(&iroh::EndpointAddr::new(new.parse().unwrap())).unwrap();
        let second = DeviceSet::sign(&account, 11, std::slice::from_ref(&new)).unwrap();
        assert!(adopt(
            std::slice::from_mut(&mut ana),
            &second,
            Some((&new, Some(&address)))
        ));
        assert_eq!(ana.endpoint_id.as_deref(), Some(new.as_str()));
        assert_eq!(ana.endpoint_addr.as_deref(), Some(address.as_str()));
        assert!(!ana.knows_endpoint(&old), "the old phone is cut off");
        // The old phone's set again: older, changes nothing.
        assert!(!adopt(std::slice::from_mut(&mut ana), &first, Some((&old, None))));
        assert_eq!(ana.endpoint_id.as_deref(), Some(new.as_str()));
    }

    #[test]
    fn a_second_device_keeps_the_primary() {
        let account = IdentityKey::generate();
        let (phone, mac) = (endpoint(), endpoint());
        let mut ana = peer(&account.peer_id());
        adopt(
            std::slice::from_mut(&mut ana),
            &DeviceSet::sign(&account, 1, std::slice::from_ref(&phone)).unwrap(),
            None,
        );
        adopt(
            std::slice::from_mut(&mut ana),
            &DeviceSet::sign(&account, 2, &[mac.clone(), phone.clone()]).unwrap(),
            Some((&mac, None)),
        );
        assert_eq!(ana.endpoint_id.as_deref(), Some(phone.as_str()));
        assert_eq!(ana.devices.len(), 1);
        assert!(ana.knows_endpoint(&mac));
    }

    #[test]
    fn the_account_key_speaks_only_until_a_set_is_seen() {
        let account = IdentityKey::generate();
        let phone = endpoint();
        let mut peers = vec![peer(&account.peer_id())];
        assert!(vouches(&peers, &account.peer_id(), None, &account.peer_id()));
        assert!(!vouches(&peers, &account.peer_id(), None, &phone));
        let set = DeviceSet::sign(&account, 1, std::slice::from_ref(&phone)).unwrap();
        assert!(vouches(&peers, &account.peer_id(), Some(&set), &phone));
        adopt(&mut peers, &set, None);
        assert!(vouches(&peers, &account.peer_id(), None, &phone));
        assert!(
            !vouches(&peers, &account.peer_id(), None, &account.peer_id()),
            "a copy of the account key can't come back as an endpoint"
        );
    }

    /// Only contacts that keep sets hear of a new one: never an agent
    /// holder or the edge (single-key), a virtual id, another identity's
    /// contact, or this account's own devices. Each set is told once.
    #[test]
    fn a_new_set_is_announced_once_to_contacts_that_keep_sets() {
        let me = IdentityKey::generate();
        let mut identity = Identity {
            id: "default".into(),
            public_key: Some(me.peer_id()),
            ..serde_json::from_value(serde_json::json!({"id": "default", "name": "Me", "active": true})).unwrap()
        };
        assert_eq!(unannounced(&identity), None, "no set, nothing to tell");
        assert!(refresh_own_set(&mut identity, &me, &[endpoint()]));
        let version = own_version(&identity).unwrap();
        assert_eq!(unannounced(&identity), Some(version));
        identity.devices_announced = Some(version);
        assert_eq!(unannounced(&identity), None);
        assert!(refresh_own_set(&mut identity, &me, &[endpoint()]));
        assert!(unannounced(&identity) > Some(version), "a newer set is news again");

        let signed = |account: &IdentityKey| {
            let mut contact = peer(&account.peer_id());
            let device = endpoint();
            apply(&mut contact, &DeviceSet::sign(account, 1, &[device]).unwrap(), None);
            contact
        };
        let ana = IdentityKey::generate();
        let holder = peer(&IdentityKey::generate().peer_id());
        let virtual_id = peer("mcp-like");
        let mut elsewhere = signed(&IdentityKey::generate());
        elsewhere.identity = "anonymous".into();
        let mut own = peer(&me.peer_id());
        own.device_set = identity.device_set.clone();
        let peers = [signed(&ana), signed(&ana), holder, virtual_id, elsewhere, own];
        assert_eq!(announce_to(&peers, &identity), vec![ana.peer_id()]);
    }

    #[test]
    fn announcements_are_known_by_their_first_line() {
        assert!(is_announcement(ANNOUNCEMENT));
        assert!(is_announcement("IDFON-DEVICES/1\n"));
        assert!(!is_announcement("IDFON-DEVICES/2"));
        assert!(!is_announcement("hello IDFON-DEVICES/1"));
    }

    #[test]
    fn own_endpoints_put_this_device_first() {
        let account = IdentityKey::generate();
        let identity = Identity {
            id: "default".into(),
            public_key: Some(account.peer_id()),
            ..serde_json::from_value(serde_json::json!({"id": "default", "name": "Me", "active": true})).unwrap()
        };
        let (this, other) = (endpoint(), endpoint());
        let mut own = peer(&account.peer_id());
        own.endpoint_id = Some(other.clone());
        assert_eq!(own_endpoints(&[own], &identity, &this), vec![this.clone(), other]);
        assert_eq!(own_endpoints(&[], &identity, &this), vec![this]);
    }
}

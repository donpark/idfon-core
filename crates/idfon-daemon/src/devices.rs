//! Device sets in the daemon (`idfon_core::devices`, docs/multi-device.md
//! §5): this device's endpoint keys, the sets its identities sign, and the
//! sets contacts sign.
//!
//! The rule all of this keeps: **a contact's endpoints come only from the
//! newest device set its account key signed.** A contact with no set is a
//! single-key node (the edge, an agent holder, a build from before the
//! split): its one endpoint is its account key, and once a set from that
//! account has been seen, the account key is never an endpoint again.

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

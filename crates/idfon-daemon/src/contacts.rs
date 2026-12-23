//! Which contact a reference names.
//!
//! A request names a contact by its account id, its handle, a name, an alias
//! or one of its endpoint ids. These are not equal. The account id is the
//! contact; a name and an alias are what you call it (a card suggests the
//! name); an endpoint id is what the contact's own signed device set says,
//! and nothing makes the endpoints it names agree. A contact whose set named
//! someone else's account id took that person's messages: lookups took the
//! first contact that matched in any way.
//!
//! So every lookup in the daemon goes through here, and only the strongest
//! kind of match there is counts:
//!
//! 1. the account id, or the handle derived from it. A reference that is any
//!    contact's id names that contact alone, also when the request is limited
//!    to an identity that doesn't know it: then it names nobody;
//! 2. a name or an alias;
//! 3. an endpoint id.

use idfon_protocol::Peer;

/// How a reference names a contact, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Named {
    Id,
    Name,
    Endpoint,
}

/// How `reference` names `peer`, if it does.
fn named(peer: &Peer, reference: &str) -> Option<Named> {
    if is_id_of(peer, reference) {
        Some(Named::Id)
    } else if peer.name == reference || peer.aliases.iter().any(|alias| alias == reference) {
        Some(Named::Name)
    } else if peer.knows_endpoint(reference) {
        Some(Named::Endpoint)
    } else {
        None
    }
}

/// Whether `reference` is `peer`'s account id or its handle (which every
/// record also holds as an alias, where another contact's name could tie it).
fn is_id_of(peer: &Peer, reference: &str) -> bool {
    peer.id == reference
        || (reference.len() == 64 && !peer.id.is_empty() && idfon_core::account_alias(&peer.id) == reference)
}

/// Every contact `reference` names, with its position in `peers` and how it
/// is named; `identity` (an id) keeps to that identity's contacts. All are
/// named the same way, the strongest there is.
pub(crate) fn matching<'a: 'r, 'r>(
    peers: &'a [Peer],
    identity: Option<&'r str>,
    reference: &'r str,
) -> impl Iterator<Item = (usize, Named, &'a Peer)> + 'r {
    let known = move |peer: &Peer| identity.is_none_or(|identity| peer.identity == identity);
    let strongest = if peers.iter().any(|peer| is_id_of(peer, reference)) {
        Some(Named::Id)
    } else {
        peers
            .iter()
            .filter(|peer| known(peer))
            .filter_map(|peer| named(peer, reference))
            .min()
    };
    peers.iter().enumerate().filter_map(move |(index, peer)| {
        let how = named(peer, reference).filter(|how| Some(*how) == strongest)?;
        known(peer).then_some((index, how, peer))
    })
}

/// The first contact `reference` names (see [`matching`]).
pub(crate) fn find<'a>(peers: &'a [Peer], identity: Option<&str>, reference: &str) -> Option<&'a Peer> {
    matching(peers, identity, reference).next().map(|(_, _, peer)| peer)
}

/// Its position in `peers`, to change it.
pub(crate) fn position(peers: &[Peer], identity: Option<&str>, reference: &str) -> Option<usize> {
    matching(peers, identity, reference).next().map(|(index, _, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(identity: &str, id: &str, name: &str, endpoints: &[&str]) -> Peer {
        let devices: Vec<_> = endpoints
            .iter()
            .skip(1)
            .map(|id| serde_json::json!({"endpoint_id": id}))
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id,
            "identity": identity,
            "name": name,
            "endpoint_id": endpoints.first(),
            "devices": devices,
            "aliases": [idfon_core::account_alias(id)],
        }))
        .unwrap()
    }

    fn ids(peers: &[Peer], identity: Option<&str>, reference: &str) -> Vec<String> {
        matching(peers, identity, reference)
            .map(|(_, _, peer)| format!("{}@{}", peer.id, peer.identity))
            .collect()
    }

    /// Security invariant: nothing a contact says of itself (its endpoints,
    /// the name on its card) takes a reference to another contact's id.
    #[test]
    fn an_id_names_its_own_contact_whatever_others_claim() {
        let bob_handle = idfon_core::account_alias("bob");
        let peers = [
            peer("default", "mallory", "Mallory", &["mallory-phone", "bob"]),
            peer("default", "eve", "bob", &["eve-phone"]),
            peer("default", "trent", &bob_handle, &["trent-phone"]),
            peer("default", "bob", "Bob", &["bob", "bob-mac"]),
        ];
        assert_eq!(ids(&peers, Some("default"), "bob"), ["bob@default"]);
        assert_eq!(ids(&peers, None, "bob"), ["bob@default"]);
        assert_eq!(ids(&peers, None, &bob_handle), ["bob@default"]);
        assert_eq!(position(&peers, None, "bob"), Some(3));
        // His name and his other device still name him.
        assert_eq!(ids(&peers, None, "Bob"), ["bob@default"]);
        assert_eq!(ids(&peers, None, "bob-mac"), ["bob@default"]);
        assert!(ids(&peers, None, "nobody").is_empty());
    }

    /// An id of a contact only another identity knows names nobody here,
    /// never whoever claims it here.
    #[test]
    fn an_id_known_to_another_identity_is_not_a_claimants() {
        let peers = [
            peer("anonymous", "mallory", "Mallory", &["mallory-phone", "bob"]),
            peer("default", "bob", "Bob", &["bob-phone"]),
        ];
        assert!(ids(&peers, Some("anonymous"), "bob").is_empty());
        assert_eq!(ids(&peers, Some("default"), "bob"), ["bob@default"]);
    }

    /// A name beats an endpoint; contacts named the same way are all there,
    /// for callers that refuse a choice.
    #[test]
    fn a_name_beats_an_endpoint_and_ties_are_kept() {
        let peers = [
            peer("default", "a", "A", &["shared", "kitchen"]),
            peer("default", "b", "kitchen", &["shared"]),
            peer("anonymous", "b", "B", &["shared"]),
        ];
        assert_eq!(ids(&peers, None, "kitchen"), ["b@default"]);
        assert_eq!(ids(&peers, Some("default"), "shared"), ["a@default", "b@default"]);
        assert_eq!(ids(&peers, None, "b"), ["b@default", "b@anonymous"]);
    }
}

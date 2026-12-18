//! Swap tokens (docs/protocol.md "Swap tokens"; idfon-home
//! `docs/contact-sharing-ux.md` 2a): adding someone from your invite link or
//! QR code adds you to them too.
//!
//! Your daemon mints a token and puts it in your card's add link: an invite
//! (Share Link: 7 days, behind a short link, `contact.link {invite}`) or the
//! QR code on screen (10 minutes, `contact.export {swap}`). Whoever adds the
//! card keeps the token and attaches it to their messages to you until one
//! of yours reaches them (`PendingSwap`, like a pending introduction). The
//! first message that brings back a token this identity minted, unused and
//! unexpired, makes its sender a contact of this identity, named as their
//! message names itself (`IDFON-FROM/1`); the token is used up, an invite's
//! short link is deleted, and the message arrives like any contact's. A
//! used, expired or unknown token adds nothing: the message is held as a
//! request, as it would be without one. A token a contact brings back (they
//! had you already) is used up too, adding nothing.
//!
//! A used invite's short link goes on [`InviteDelete`]s, kept until the edge
//! confirms the delete or the link would have expired anyway, and retried at
//! every start (links.rs `delete_used_invites_later`).
//!
//! Attacker: a stranger, anyone who knows the endpoint id, sending a message
//! with a token. Authorization: the token is 128 random bits that only this
//! identity's own link or code carries, checked against this identity's own
//! tokens (the identity whose endpoint the message reached), and used once.
//! It adds only the message's signer (`sender.peer_id`, which the signature
//! proves), and only when the connection's authenticated QUIC remote is the
//! endpoint the message claims (the transport's `remote_endpoint_addr`, for
//! that endpoint id; room gossip drops the param, so a relayed message
//! never carries it). A blocked sender stays blocked. Tokens are minted
//! only over the local RPCs; no peer reaches those.

use idfon_protocol::{is_swap_token, MessageEnvelope};
use sha2::{Digest, Sha256};

use super::Store;

/// An invite from Share Link works this long unless it is used.
pub(crate) const INVITE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// A QR code on screen works this long unless it is used.
pub(crate) const QR_TTL_SECS: u64 = 10 * 60;
/// Live tokens kept per identity; minting past it drops the oldest.
const MAX_TOKENS_PER_IDENTITY: usize = 64;
/// The longest name a returned message may give the new contact
/// (`IDFON-FROM/1` allows 60 characters).
const MAX_NAME_CHARS: usize = 60;

/// Where a token went out: an invite link or the QR code.
pub(crate) const VIA_LINK: &str = "link";
pub(crate) const VIA_QR: &str = "qr";

/// A token this identity minted, until it is used or expires (persisted).
/// Only its hash is kept: the token itself is in the link.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SwapToken {
    pub identity: String,
    /// SHA-256 of the token, hex.
    pub hash: String,
    /// Unix seconds.
    pub expires: u64,
    /// [`VIA_LINK`] or [`VIA_QR`].
    pub via: String,
    /// The invite's short-link slug, once the edge made one; deleted when the
    /// token is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// The edge the invite was published to (`contact.link`'s `url`; the
    /// in-process daemon has no edge of its own); `None` is the configured
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<String>,
}

/// A used invite's short link still to delete at the edge (persisted).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct InviteDelete {
    pub identity: String,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<String>,
    /// When the link would have expired at the edge anyway (unix seconds).
    pub until: u64,
}

/// A token from a card we added, attached to our messages to its owner until
/// a message from them arrives (persisted).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingSwap {
    pub identity: String,
    pub peer_id: String,
    pub token: String,
    /// When to stop attaching it: the owner's invite can't outlive this.
    pub expires: u64,
}

/// A token this identity used up: how it went out.
#[derive(Debug, Clone)]
pub(crate) struct Used {
    pub via: String,
}

fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A fresh token: 16 bytes from the OS CSPRNG, as 32 hex characters.
fn fresh_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(hex::encode(bytes))
}

fn prune(state: &mut Store, now: u64) {
    state.swap_tokens.retain(|token| token.expires > now);
    state.pending_swaps.retain(|pending| pending.expires > now);
    state.invite_deletes.retain(|delete| delete.until > now);
}

/// Mints a token for `identity` that works for `ttl` seconds → `(token,
/// expires)`. The caller saves.
pub(crate) fn mint(state: &mut Store, identity: &str, via: &str, ttl: u64, now: u64) -> std::io::Result<(String, u64)> {
    prune(state, now);
    let live = state
        .swap_tokens
        .iter()
        .filter(|token| token.identity == identity)
        .count();
    if live >= MAX_TOKENS_PER_IDENTITY {
        if let Some(oldest) = state
            .swap_tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| token.identity == identity)
            .min_by_key(|(_, token)| token.expires)
            .map(|(index, _)| index)
        {
            state.swap_tokens.remove(oldest);
        }
    }
    let token = fresh_token()?;
    let expires = now + ttl;
    state.swap_tokens.push(SwapToken {
        identity: identity.into(),
        hash: hash(&token),
        expires,
        via: via.into(),
        slug: None,
        edge: None,
    });
    Ok((token, expires))
}

/// The invite's short link was made at `edge`: keep its slug to delete when
/// used.
pub(crate) fn set_slug(state: &mut Store, identity: &str, token: &str, slug: &str, edge: Option<String>) {
    let hash = hash(token);
    if let Some(minted) = state
        .swap_tokens
        .iter_mut()
        .find(|minted| minted.identity == identity && minted.hash == hash)
    {
        minted.slug = Some(slug.into());
        minted.edge = edge;
    }
}

/// Drops a token that never went out (its short link failed).
pub(crate) fn forget(state: &mut Store, identity: &str, token: &str) {
    let hash = hash(token);
    state
        .swap_tokens
        .retain(|minted| !(minted.identity == identity && minted.hash == hash));
}

/// Uses up `token` if `identity` minted it and it hasn't expired; an
/// invite's short link joins the deletes ([`invite_deletes_due`]). The
/// caller saves.
pub(crate) fn take(state: &mut Store, identity: &str, token: &str, now: u64) -> Option<Used> {
    prune(state, now);
    if !is_swap_token(token) {
        return None;
    }
    let hash = hash(token);
    let index = state
        .swap_tokens
        .iter()
        .position(|minted| minted.identity == identity && minted.hash == hash)?;
    let used = state.swap_tokens.remove(index);
    if let Some(slug) = used.slug {
        state.invite_deletes.push(InviteDelete {
            identity: identity.into(),
            slug,
            edge: used.edge,
            until: used.expires,
        });
    }
    Some(Used { via: used.via })
}

/// The used invites' links still to delete at the edge.
pub(crate) fn invite_deletes_due(state: &mut Store, now: u64) -> Vec<InviteDelete> {
    prune(state, now);
    state.invite_deletes.clone()
}

/// The edge deleted `done` (or no longer had it). True when it was listed
/// (the caller saves).
pub(crate) fn invite_deleted(state: &mut Store, done: &InviteDelete) -> bool {
    let before = state.invite_deletes.len();
    state.invite_deletes.retain(|delete| delete != done);
    state.invite_deletes.len() != before
}

/// The token to attach to a message to `peer_id`, if one is pending.
pub(crate) fn pending_token(state: &Store, identity: &str, peer_id: &str, now: u64) -> Option<String> {
    state
        .pending_swaps
        .iter()
        .find(|pending| pending.identity == identity && pending.peer_id == peer_id && pending.expires > now)
        .map(|pending| pending.token.clone())
}

/// Keeps `token` (from the card of `peer_id`, just added) to attach to our
/// messages to them. The caller saves.
pub(crate) fn set_pending(state: &mut Store, identity: &str, peer_id: &str, token: &str, now: u64) {
    clear_pending(state, identity, peer_id);
    state.pending_swaps.push(PendingSwap {
        identity: identity.into(),
        peer_id: peer_id.into(),
        token: token.into(),
        expires: now + INVITE_TTL_SECS,
    });
}

/// A message from `peer_id` arrived (or they were removed): stop attaching.
/// True when something was removed (the caller saves).
pub(crate) fn clear_pending(state: &mut Store, identity: &str, peer_id: &str) -> bool {
    let before = state.pending_swaps.len();
    state
        .pending_swaps
        .retain(|pending| !(pending.identity == identity && pending.peer_id == peer_id));
    state.pending_swaps.len() != before
}

/// The name a message gives its sender (`IDFON-FROM/1`, chat-envelopes.md):
/// one line, trimmed, at most 60 characters, no control characters.
pub(crate) fn claimed_name(text: &str) -> Option<String> {
    use base64::Engine as _;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.trim_end() != "IDFON-FROM/1" {
            continue;
        }
        let encoded = lines.next()?.trim().strip_prefix("name=")?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
        let name: String = String::from_utf8(bytes)
            .ok()?
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
            return None;
        }
        return Some(name.to_owned());
    }
    None
}

/// The new contact's name: the one their message gives, else with a short id
/// when another contact of `identity` has it, else the short id alone.
pub(crate) fn contact_name(state: &Store, identity: &str, envelope: &MessageEnvelope) -> String {
    let idfon_protocol::MessageContent::Text { text } = &envelope.content;
    let sender = &envelope.sender.peer_id;
    let taken = |name: &str| {
        state
            .peers
            .iter()
            .any(|peer| peer.identity == identity && peer.name == name)
    };
    if let Some(name) = claimed_name(text) {
        if !taken(&name) {
            return name;
        }
        let short: String = sender.chars().take(6).collect();
        let marked = format!("{name} ({short})");
        if !taken(&marked) {
            return marked;
        }
    }
    super::short_peer_name(state, identity, sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(name: &str) -> String {
        use base64::Engine as _;
        format!(
            "Hi\nIDFON-FROM/1\nname={}",
            base64::engine::general_purpose::STANDARD.encode(name)
        )
    }

    #[test]
    fn a_claimed_name_is_one_short_clean_line() {
        assert_eq!(claimed_name(&from("Jane")).as_deref(), Some("Jane"));
        assert_eq!(claimed_name(&from("  Jane  ")).as_deref(), Some("Jane"));
        assert_eq!(
            claimed_name(&from("Ja\nne")).as_deref(),
            Some("Jane"),
            "control characters go"
        );
        assert_eq!(claimed_name(&from(&"x".repeat(61))), None, "too long");
        assert_eq!(claimed_name(&from("   ")), None);
        assert_eq!(claimed_name("Hi\nIDFON-FROM/1\nname=!!!"), None, "not base64");
        assert_eq!(claimed_name("just text"), None);
    }

    #[test]
    fn a_token_is_used_once_by_the_identity_that_minted_it_before_it_expires() {
        let dir = std::env::temp_dir().join(format!("idfond-swaps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = Store::load(&dir).unwrap();
        let now = 1_800_000_000;
        let (token, expires) = mint(&mut state, "default", VIA_LINK, INVITE_TTL_SECS, now).unwrap();
        assert_eq!(token.len(), 32);
        assert!(is_swap_token(&token));
        assert_eq!(expires, now + INVITE_TTL_SECS);
        assert!(
            state.swap_tokens.iter().all(|minted| minted.hash != token),
            "only the hash is kept"
        );
        set_slug(
            &mut state,
            "default",
            &token,
            "k3x9q2mpz7",
            Some("https://edge.example".into()),
        );

        assert!(
            take(&mut state, "anonymous", &token, now).is_none(),
            "another identity's"
        );
        assert!(
            take(&mut state, "default", "0".repeat(32).as_str(), now).is_none(),
            "unknown"
        );
        assert!(take(&mut state, "default", "not a token!", now).is_none(), "malformed");
        let used = take(&mut state, "default", &token, now + 1).expect("used once");
        assert_eq!(used.via, VIA_LINK);
        let deletes = invite_deletes_due(&mut state, now + 1);
        assert_eq!(
            deletes,
            vec![InviteDelete {
                identity: "default".into(),
                slug: "k3x9q2mpz7".into(),
                edge: Some("https://edge.example".into()),
                until: expires,
            }],
            "its link is to delete, at the edge it went to"
        );
        assert!(take(&mut state, "default", &token, now + 2).is_none(), "not twice");
        assert!(invite_deleted(&mut state, &deletes[0]));
        assert!(invite_deletes_due(&mut state, now + 2).is_empty());

        let (qr, _) = mint(&mut state, "default", VIA_QR, QR_TTL_SECS, now).unwrap();
        assert!(take(&mut state, "default", &qr, now + QR_TTL_SECS).is_none(), "expired");

        for _ in 0..MAX_TOKENS_PER_IDENTITY + 5 {
            mint(&mut state, "default", VIA_LINK, INVITE_TTL_SECS, now).unwrap();
        }
        assert_eq!(state.swap_tokens.len(), MAX_TOKENS_PER_IDENTITY, "capped per identity");

        set_pending(&mut state, "default", "peer-1", &token, now);
        assert_eq!(
            pending_token(&state, "default", "peer-1", now).as_deref(),
            Some(token.as_str())
        );
        assert_eq!(
            pending_token(&state, "default", "peer-1", now + INVITE_TTL_SECS),
            None,
            "stops attaching"
        );
        assert!(clear_pending(&mut state, "default", "peer-1"));
        assert_eq!(pending_token(&state, "default", "peer-1", now), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

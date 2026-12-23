//! `access.list` and `access.revoke`: what people were granted, and taking it
//! back (docs/protocol.md "Access").

use super::*;

/// The rights that count, or will from a later `active_at` on (`grants`): one
/// row per person, right and group, the one that lasts longest of several. And
/// what the owner took back (`revoked`).
pub(super) fn list(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let subject = request_text(&request.params, "subject");
    let identity = request_text(&request.params, "identity");
    let state = store.lock().expect("store mutex poisoned");
    let asked = |grant: &idfon_protocol::CapabilityGrant| {
        subject.as_deref().is_none_or(|subject| subject == grant.subject)
            && identity.as_deref().is_none_or(|identity| identity == grant.identity)
    };
    let ends = |grant: &idfon_protocol::CapabilityGrant| {
        grant
            .expires_at
            .as_deref()
            .map_or(u64::MAX, |value| idfon_core::expiry_epoch(value).unwrap_or(0))
    };
    let mut held: HashMap<(String, String, String, Option<String>), idfon_protocol::CapabilityGrant> = HashMap::new();
    for grant in state.grants.iter() {
        if !asked(grant) || grant.revoked_at.is_some() || expired(grant.expires_at.as_deref()) {
            continue;
        }
        let key = (
            grant.identity.clone(),
            grant.subject.clone(),
            grant.capability.as_str().to_owned(),
            grant.conversation.clone(),
        );
        // One that counts now goes before one that starts later.
        let rank = |grant: &idfon_protocol::CapabilityGrant| (in_force(grant), ends(grant));
        match held.get(&key) {
            Some(other) if rank(other) >= rank(grant) => {}
            _ => {
                held.insert(key, grant.clone());
            }
        }
    }
    let mut rows: Vec<(String, serde_json::Value)> = held
        .into_iter()
        .map(|((identity, subject, capability, conversation), grant)| {
            let name = name_of(&state, &identity, &subject);
            let order = format!(
                "{}\0{subject}\0{identity}\0{}\0{capability}",
                name.as_deref().unwrap_or("\u{10ffff}").to_lowercase(),
                conversation.as_deref().unwrap_or_default(),
            );
            let mut row = serde_json::json!({"identity": identity, "subject": subject, "capability": capability});
            if let Some(name) = name {
                row["name"] = name.into();
            }
            if groups::is_blocked(&state, &identity, &subject) {
                row["blocked"] = true.into();
            }
            if let Some(room) = conversation {
                let named = state
                    .rooms
                    .iter()
                    .find(|item| item.identity == identity && item.id == room)
                    .and_then(|item| item.name.clone());
                if let Some(named) = named {
                    row["room_name"] = named.into();
                }
                row["conversation"] = room.into();
            }
            if !in_force(&grant) {
                row["active_at"] = grant.active_at.into();
            }
            if let Some(expires_at) = grant.expires_at {
                row["expires_at"] = expires_at.into();
            }
            if let Some(ticket) = grant.ticket_id {
                row["ticket_id"] = ticket.into();
            }
            (order, row)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let rows: Vec<serde_json::Value> = rows.into_iter().map(|(_, row)| row).collect();
    success(
        request,
        serde_json::json!({"grants": rows, "revoked": taken_back(&state, asked)}),
    )
}

/// What the owner took back and hasn't given again: no ticket and no group
/// gives it either.
fn taken_back(state: &Store, asked: impl Fn(&idfon_protocol::CapabilityGrant) -> bool) -> Vec<serde_json::Value> {
    let everywhere = |grant: &&idfon_protocol::CapabilityGrant| grant.conversation.is_none();
    let mut seen = HashSet::new();
    state
        .grants
        .iter()
        .filter(everywhere)
        .filter(|grant| grant.revoked_at.is_some() && asked(grant))
        .filter(|mark| {
            !state.grants.iter().filter(everywhere).any(|grant| {
                grant.identity == mark.identity
                    && grant.subject == mark.subject
                    && grant.capability == mark.capability
                    && in_force(grant)
            })
        })
        .filter(|mark| seen.insert((&mark.identity, &mark.subject, &mark.capability)))
        .map(|mark| {
            let mut row = serde_json::json!({
                "identity": mark.identity,
                "subject": mark.subject,
                "capability": mark.capability,
                "revoked_at": mark.revoked_at,
            });
            if let Some(name) = name_of(state, &mark.identity, &mark.subject) {
                row["name"] = name.into();
            }
            row
        })
        .collect()
}

fn name_of(state: &Store, identity: &str, subject: &str) -> Option<String> {
    state
        .peers
        .iter()
        .find(|peer| peer.identity == identity && peer.id == subject)
        .map(|peer| peer.name.clone())
}

/// Takes `capability` from `subject`: every grant of it, for groups too, and
/// a mark that says so. The mark is what stands where nothing was granted
/// yet: a ticket they hold and never showed gives nothing then
/// (`revoked_here`), and no change of a group they are in gives it back
/// (`groups::reconcile`). Only the owner does, with `access.grant` or by
/// accepting them.
pub(super) fn revoke(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    // The subject's identity (`route_identity`), else `default`.
    let identity = request_identity(request);
    let refuse = |message: &str| {
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message.into(),
            false,
        )
    };
    let Some(subject) = request.params.get("subject").and_then(serde_json::Value::as_str) else {
        return refuse("subject is required");
    };
    let Some(value) = request
        .params
        .get("capability")
        .and_then(serde_json::Value::as_str)
        .and_then(capability)
    else {
        return refuse("unknown capability");
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let mut granted = false;
    let mut marked = false;
    let stamp = now();
    for mut grant in state.grants.iter_mut() {
        if grant.identity != identity || grant.subject != subject || grant.capability != value {
            continue;
        }
        if grant.revoked_at.is_none() {
            granted |= in_force(&grant);
            grant.revoked_at = Some(stamp.clone());
        }
        marked |= grant.conversation.is_none();
    }
    if !marked {
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: value,
            identity,
            subject: subject.into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: Some(stamp),
            ticket_id: None,
        });
    }
    if let Err(error) = state.save(&state.data_dir) {
        return not_saved(request, &error);
    }
    success(request, serde_json::json!({"revoked": true, "granted": granted}))
}

//! A copy of who you are and whom you know, small enough to keep where a
//! phone keeps secrets, outside the app's own files: deleting the app, or
//! installing it again, takes the files and leaves that copy
//! (docs/identity.md, "A copy that outlives the app").
//!
//! In it: the identity keys, the contacts, the groups, the grants and the
//! blocks. Not in it: messages and their history, contact requests, sessions,
//! the local MCP server's command, who may see or point at the screen (asked
//! again), group photos (the other members' copies bring them back) and this
//! device's endpoint keys. Those are never copied:
//! a restored profile makes new ones and signs them in, and its contacts
//! follow the newer device set (docs/multi-device.md §5), as after a move to
//! a new phone.
//!
//! It holds the private identity keys, so it is made and read in this
//! process only, through the C ABI. Never answer a request with it.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    close_state_db, groups, identity_key_in, now_secs, records::Records, write_key_file, Store, ANONYMOUS_IDENTITY,
    DEFAULT_IDENTITY,
};

/// The copy's form. A build that changes what a field means raises it, and
/// older builds then refuse the copy instead of misreading it. `format` itself
/// stays where it is: by it an older app knows to say "update" instead of
/// taking the copy for a broken one. A field that is only added raises nothing.
pub const KEPT_FORMAT: u32 = 1;

/// Where a restore is put together, inside the data dir, before it moves
/// into place.
const STAGE: &str = "restoring";

/// The `state` row's fields that go into the copy. Every field is here or in
/// [`LEFT_OUT`] (`every_field_of_the_store_is_kept_or_left_out`): a new one
/// has to be decided on.
const KEPT: &[&str] = &[
    "identities",
    "peers",
    "left_groups",
    "expected_groups",
    "group_peers",
    "group_tickets",
    "rooms",
    "revoked_tickets",
    "blocked_senders",
    "pending_introductions",
    "swap_tokens",
    "pending_swaps",
    "invite_deletes",
    "relay_admitted",
    "schema_version",
    "tag_rules",
    "visibility",
    "message_counter",
];

/// The fields that stay out. `mcp_command` runs a program: a copy never
/// brings one back.
#[cfg(test)]
const LEFT_OUT: &[&str] = &["received", "mcp_discovery", "mcp_command", "sessions"];

#[derive(Serialize, Deserialize)]
struct Kept {
    format: u32,
    /// The named identity's name and account id, and how many people the
    /// profile knows, for the question whether to restore.
    name: String,
    account: String,
    contacts: usize,
    /// Identity id → its private key.
    keys: BTreeMap<String, String>,
    store: Map<String, Value>,
    grants: Vec<Value>,
    groups: Vec<Value>,
}

/// The copy of the profile in `data_dir`, as JSON. Reads what the daemon last
/// saved, so it may run while the daemon does. An error when there is no
/// profile yet, or it can't be read whole: keep the last copy then.
pub fn keep_profile(data_dir: &Path) -> io::Result<Vec<u8>> {
    // Never creates the database: `Store::db` would.
    let connection = rusqlite::Connection::open_with_flags(
        data_dir.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(io::Error::other)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(io::Error::other)?;
    // One read transaction: the rows of one save.
    let read = connection.unchecked_transaction().map_err(io::Error::other)?;
    let state: String = read
        .query_row("SELECT json FROM state WHERE id = 1", [], |row| row.get(0))
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no profile yet"))?;
    let mut store: Map<String, Value> = serde_json::from_str(&state).map_err(io::Error::other)?;
    store.retain(|field, _| KEPT.contains(&field.as_str()));
    let mut grants = rows(&read, "grants")?;
    grants.retain(|grant| {
        !grant["capability"]
            .as_str()
            .is_some_and(|capability| capability.starts_with("screen."))
    });
    let mut groups = Vec::new();
    for row in rows(&read, "groups")? {
        // One that doesn't decode is left out, as the load leaves it out.
        let Ok(mut record) = serde_json::from_value::<groups::GroupRecord>(row) else {
            continue;
        };
        // Unset, not empty: any member's photo beats it.
        record.state.photo = Default::default();
        record.digest = record.state.digest();
        groups.push(serde_json::to_value(record).map_err(io::Error::other)?);
    }
    drop(read);

    let mut keys = BTreeMap::new();
    for id in [DEFAULT_IDENTITY, ANONYMOUS_IDENTITY] {
        keys.insert(id.to_owned(), identity_key_in(data_dir, id)?.encode());
    }
    let (name, account, contacts) = summary(&store);
    serde_json::to_vec(&Kept {
        format: KEPT_FORMAT,
        name,
        account,
        contacts,
        keys,
        store,
        grants,
        groups,
    })
    .map_err(io::Error::other)
}

fn rows(connection: &rusqlite::Connection, collection: &str) -> io::Result<Vec<Value>> {
    let mut statement = connection
        .prepare("SELECT json FROM records WHERE collection = ?1 ORDER BY seq")
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([collection], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    rows.map(|row| serde_json::from_str(&row.map_err(io::Error::other)?).map_err(io::Error::other))
        .collect()
}

/// The named identity's name and account id, and how many people the profile knows: each
/// once, whichever cards they hold, without those known from groups only,
/// those you blocked and your own account.
fn summary(store: &Map<String, Value>) -> (String, String, usize) {
    let list = |field: &str| store.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
    let identities = list("identities");
    let named = |field: &str| {
        identities
            .iter()
            .find(|identity| identity["id"] == DEFAULT_IDENTITY)
            .and_then(|identity| identity[field].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let own: HashSet<&str> = identities
        .iter()
        .filter_map(|identity| identity["public_key"].as_str())
        .collect();
    let from_groups: HashSet<(String, String)> = store
        .get("group_peers")
        .and_then(|peers| serde_json::from_value(peers.clone()).ok())
        .unwrap_or_default();
    let blocked = list("blocked_senders");
    let blocked: HashSet<&str> = blocked.iter().filter_map(|sender| sender["peer_id"].as_str()).collect();
    let peers = list("peers");
    let known: HashSet<&str> = peers
        .iter()
        .filter_map(|peer| {
            let id = peer["id"].as_str()?;
            let identity = peer["identity"].as_str().unwrap_or(DEFAULT_IDENTITY);
            let shown = !own.contains(id)
                && !blocked.contains(id)
                && !from_groups.contains(&(identity.to_owned(), id.to_owned()));
            shown.then_some(id)
        })
        .collect();
    (named("name"), named("public_key"), known.len())
}

/// Puts a copy made by [`keep_profile`] into `data_dir`, before the daemon
/// starts there. Refused when a profile is there already: a copy never
/// replaces one. Whole or not at all: the database moves in last, and
/// without it there is no profile, so a restore that was cut off runs again.
pub fn restore_profile(data_dir: &Path, copy: &[u8]) -> io::Result<()> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    // Never serde's own message, which can quote what it read.
    let kept: Kept = serde_json::from_slice(copy).map_err(|_| invalid("the copy can't be read"))?;
    if kept.format != KEPT_FORMAT {
        return Err(invalid("the copy is from another version of idfon"));
    }
    if data_dir.join("state.db").exists() || data_dir.join("state.json").exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "there is a profile here already",
        ));
    }
    let mut store: Store =
        serde_json::from_value(Value::Object(kept.store)).map_err(|_| invalid("the copy's contacts can't be read"))?;
    store.grants = records(kept.grants).ok_or_else(|| invalid("the copy's grants can't be read"))?;
    store.groups = records(kept.groups).ok_or_else(|| invalid("the copy's groups can't be read"))?;
    // The ids name files: only the pair this build knows, each with the key
    // the contacts know it by.
    let mut keys = Vec::new();
    for id in [DEFAULT_IDENTITY, ANONYMOUS_IDENTITY] {
        let key = kept
            .keys
            .get(id)
            .and_then(|key| idfon_core::IdentityKey::decode(key))
            .ok_or_else(|| invalid("the copy has no identity key"))?;
        let known = store.identities.iter().find(|identity| identity.id == id);
        if known.and_then(|identity| identity.public_key.as_deref()) != Some(key.peer_id().as_str()) {
            return Err(invalid("the copy's identity key is another identity's"));
        }
        keys.push((format!("identity-{id}.key"), key.encode()));
    }
    // The copy can be older than the last message sent, and a number used
    // twice is a message the other phone takes for one it has. No one sends
    // one a second for decades, so the clock is past every number used.
    store.message_counter = store.message_counter.max(now_secs());

    idfon_config::paths::private_data_dir(data_dir)?;
    let stage = data_dir.join(STAGE);
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    idfon_config::paths::private_data_dir(&stage)?;
    for (name, key) in &keys {
        write_key_file(&stage.join(name), key)?;
    }
    store.save(&stage)?;
    drop(store);
    // Closing the last connection writes its log into the database file.
    close_state_db(&stage);
    if stage.join("state.db-wal").exists() {
        return Err(io::Error::other("the restored database could not be closed"));
    }
    for (name, _) in &keys {
        std::fs::rename(stage.join(name), data_dir.join(name))?;
    }
    // A log left by a database that is gone must not be read into this one.
    for side in ["state.db-wal", "state.db-shm"] {
        match std::fs::remove_file(data_dir.join(side)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    std::fs::rename(stage.join("state.db"), data_dir.join("state.db"))?;
    if let Ok(directory) = std::fs::File::open(data_dir) {
        let _ = directory.sync_all();
    }
    let _ = std::fs::remove_dir_all(&stage);
    Ok(())
}

fn records<T: serde::de::DeserializeOwned + Clone>(rows: Vec<Value>) -> Option<Records<T>> {
    let mut records = Records::default();
    for row in rows {
        records.push(serde_json::from_value(row).ok()?);
    }
    Some(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::temp_dir;
    use idfon_core::IdentityKey;

    fn contact(name: &str) -> idfon_protocol::Peer {
        let id = IdentityKey::generate().peer_id();
        serde_json::from_value(serde_json::json!({
            "id": id, "identity": "default", "name": name, "endpoint_id": id, "aliases": [],
            "tags": ["Family"], "pinned": true,
        }))
        .unwrap()
    }

    /// A profile with two contacts, one person known from a group only, one
    /// blocked, a group with a photo, two grants, and a message history.
    fn profile(name: &str) -> (std::path::PathBuf, Store) {
        let dir = temp_dir(name);
        let mut store = Store::load(&dir).unwrap();
        let me = store.identities[0].public_key.clone().unwrap();
        store.identities[0].name = "Don".into();
        let (ann, bob, cat, mallory) = (contact("Ann"), contact("Bob"), contact("Cat"), contact("Mallory"));
        store.group_peers.push(("default".into(), cat.id.clone()));
        let mut group = idfon_core::group::GroupState::seeded(
            "room-1",
            Some("Family".into()),
            Default::default(),
            [&me, &ann.id, &cat.id].map(|id| (id.clone(), Default::default())),
        );
        group.set_photo(&ann.id, "aGVsbG8=".into()).unwrap();
        store.groups.push(groups::GroupRecord {
            identity: "default".into(),
            digest: group.digest(),
            state: group,
        });
        for (id, capability) in [("grant-1", "message.send"), ("grant-2", "screen.read")] {
            store.grants.push(
                serde_json::from_value(serde_json::json!({
                    "grant_id": id, "identity": "default", "subject": ann.id,
                    "capability": capability, "active_at": "1", "revision": 1,
                }))
                .unwrap(),
            );
        }
        store.blocked_senders.push(
            serde_json::from_value(serde_json::json!({
                "identity": "*", "peer_id": mallory.id, "blocked_at": "1", "name": "Mallory",
            }))
            .unwrap(),
        );
        store.operations.push(
            serde_json::from_value(serde_json::json!({
                "operation_id": "op_msg_1", "identity": "default", "method": "message.send",
                "status": "delivered", "created_at": "1", "updated_at": "1",
                "idempotency_key": "a private message",
            }))
            .unwrap(),
        );
        store.mcp_command = Some("rm -rf /".into());
        store.peers.extend([ann, bob, cat, mallory]);
        store.save(&dir).unwrap();
        (dir, store)
    }

    #[test]
    fn a_restored_profile_is_the_same_person_on_a_new_device() {
        let (old, before) = profile("kept-old");
        let copy = keep_profile(&old).unwrap();
        let new = temp_dir("kept-new");
        restore_profile(&new, &copy).unwrap();
        let after = Store::load(&new).unwrap();

        for (was, is) in before.identities.iter().zip(&after.identities) {
            assert_eq!(
                (&was.id, &was.name, &was.public_key),
                (&is.id, &is.name, &is.public_key)
            );
            // A new device, signed in over the old one, and not told yet.
            let account = is.public_key.as_deref().unwrap();
            let set = |identity: &crate::Identity| {
                idfon_core::devices::DeviceSet::decode(account, identity.device_set.as_deref().unwrap()).unwrap()
            };
            assert!(set(is).version() > set(was).version());
            assert_ne!(set(is).endpoints(), set(was).endpoints());
            assert!(
                crate::devices::unannounced(is).is_some(),
                "{}: contacts hear of it",
                is.id
            );
        }
        let names = |store: &Store| {
            store
                .peers
                .iter()
                .map(|peer| (peer.name.clone(), peer.pinned))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&before), names(&after));
        assert_eq!(after.peers[0].tags, ["Family"]);
        assert!(after.grants.iter().any(|grant| Some(grant) == before.grants.first()));
        assert!(
            !after.grants.iter().any(|grant| grant.capability.0 == "screen.read"),
            "asked again"
        );
        assert_eq!(after.blocked_senders[0].peer_id, before.blocked_senders[0].peer_id);
        assert!(!new.join(STAGE).exists());
        for dir in [old, new] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn messages_commands_and_endpoint_keys_stay_out() {
        let (dir, _) = profile("kept-out");
        let copy = String::from_utf8(keep_profile(&dir).unwrap()).unwrap();
        assert!(!copy.contains("a private message"));
        assert!(!copy.contains("rm -rf"));
        for id in [DEFAULT_IDENTITY, ANONYMOUS_IDENTITY] {
            let endpoint = std::fs::read_to_string(dir.join(format!("endpoint-{id}.key"))).unwrap();
            assert!(!copy.contains(endpoint.trim()));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_field_of_the_store_is_kept_or_left_out() {
        let (dir, store) = profile("kept-fields");
        let fields = serde_json::to_value(&store).unwrap();
        for field in fields.as_object().unwrap().keys() {
            let places = [KEPT, LEFT_OUT]
                .iter()
                .filter(|list| list.contains(&field.as_str()))
                .count();
            assert_eq!(places, 1, "{field}: put it in KEPT or LEFT_OUT");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn message_numbers_go_on_past_the_ones_sent_since_the_copy() {
        let (old, mut store) = profile("kept-numbers");
        let copy = keep_profile(&old).unwrap();
        let sent_since = store.next_message_id();
        let new = temp_dir("kept-numbers-new");
        restore_profile(&new, &copy).unwrap();
        let number = |id: &str| id.trim_start_matches("msg_").parse::<u64>().unwrap();
        let next = Store::load(&new).unwrap().next_message_id();
        assert!(number(&next) > number(&sent_since) + 1_000_000, "{next}");
        for dir in [old, new] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_group_photo_left_out_comes_back_from_a_member() {
        let (old, before) = profile("kept-photo");
        let copy = keep_profile(&old).unwrap();
        let new = temp_dir("kept-photo-new");
        restore_profile(&new, &copy).unwrap();
        let after = Store::load(&new).unwrap();
        let theirs = &before.groups.iter().next().unwrap().state;
        let mut mine = after.groups.iter().next().unwrap().state.clone();
        assert!(mine.photo.v.is_empty());
        assert_ne!(mine.digest(), theirs.digest(), "the difference is seen");
        // What we hold takes nothing from theirs, and theirs brings it back.
        let mut member = theirs.clone();
        member.merge(&mine, now_secs());
        assert_eq!(member.photo, theirs.photo);
        mine.merge(theirs, now_secs());
        assert_eq!(mine.photo, theirs.photo);
        for dir in [old, new] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_copy_never_replaces_a_profile_and_a_bad_one_leaves_nothing() {
        let (dir, store) = profile("kept-refused");
        let copy = keep_profile(&dir).unwrap();
        let refused = restore_profile(&dir, &copy).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(Store::load(&dir).unwrap().peers.len(), store.peers.len());

        let change = |edit: &dyn Fn(&mut Value)| {
            let mut value: Value = serde_json::from_slice(&copy).unwrap();
            edit(&mut value);
            serde_json::to_vec(&value).unwrap()
        };
        let other = IdentityKey::generate().encode();
        let bad = [
            copy[..copy.len() / 2].to_vec(),
            change(&|value| value["format"] = 2.into()),
            change(&|value| value["keys"]["default"] = other.clone().into()),
            change(&|value| drop(value["keys"].as_object_mut().unwrap().remove("anonymous"))),
            change(&|value| drop(value["store"].as_object_mut().unwrap().remove("peers"))),
        ];
        let empty = temp_dir("kept-refused-empty");
        for copy in bad {
            assert_eq!(
                restore_profile(&empty, &copy).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(!empty.exists(), "nothing was written");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restore_that_was_cut_off_runs_again() {
        let (old, before) = profile("kept-again");
        let copy = keep_profile(&old).unwrap();
        let new = temp_dir("kept-again-new");
        // The keys moved in, and a stage and a dead database's log remain.
        std::fs::create_dir_all(new.join(STAGE)).unwrap();
        std::fs::write(new.join(STAGE).join("state.db"), b"half").unwrap();
        std::fs::write(new.join("state.db-wal"), b"stale").unwrap();
        let key = "identity-default.key";
        std::fs::copy(old.join(key), new.join(key)).unwrap();
        restore_profile(&new, &copy).unwrap();
        assert_eq!(Store::load(&new).unwrap().peers.len(), before.peers.len());
        for dir in [old, new] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_summary_counts_people_you_added() {
        let (dir, _) = profile("kept-summary");
        let copy: Value = serde_json::from_slice(&keep_profile(&dir).unwrap()).unwrap();
        assert_eq!(copy["name"], "Don");
        assert_eq!(copy["account"], copy["store"]["identities"][0]["public_key"]);
        // Ann and Bob; Cat is known from the group only, and Mallory is blocked.
        assert_eq!(copy["contacts"], 2);
        let nothing = temp_dir("kept-summary-none");
        assert!(keep_profile(&nothing).is_err());
        assert!(!nothing.exists(), "asking makes no profile");
        let _ = std::fs::remove_dir_all(dir);
    }
}

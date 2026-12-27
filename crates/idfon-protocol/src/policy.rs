//! What a group shares about its calls: small named choices, so that a new
//! kind of call is a new set of values, not a new kind of group.
//!
//! The group holds them as text, `key` to `value`, each a fact of its own
//! (idfon-core `group.rs`), and passes on the ones a build doesn't know. The
//! code asks for a policy, never for what the group is used as.
//!
//! | Key | Values | Without it |
//! | --- | --- | --- |
//! | `close` | `empty`: a call ends when its last member leaves; `never` | `empty` |
//!
//! A policy a build doesn't know changes nothing there, which is safe for one
//! like `close`. One that isn't safe to ignore is named by the joins of those
//! who follow it (`needs=`, [`crate::room_call`]); so is a new value of an old
//! one, under a name of its own.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Policies as a group shares them.
pub type Shared = BTreeMap<String, String>;

const CLOSE: &str = "close";
/// The policies a join may name that this build follows: none so far.
const FOLLOWED: &[&str] = &[];

/// When a group's call is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Close {
    /// When its last member leaves.
    #[default]
    Empty,
    /// It stays open empty, and a later join re-enters it.
    Never,
}

impl Close {
    pub fn of(policies: &Shared) -> Self {
        match policies.get(CLOSE).map(String::as_str) {
            Some("never") => Self::Never,
            _ => Self::Empty,
        }
    }
}

/// Whether this build knows the policy and the value (empty: cleared). It has
/// no business setting any other for the others.
pub fn is_known(key: &str, value: &str) -> bool {
    matches!((key, value), (CLOSE, "" | "empty" | "never"))
}

/// Lays `changed` over `held`: an empty value clears a policy.
pub fn change(held: &mut Shared, changed: Shared) {
    held.extend(changed);
    held.retain(|_, value| !value.is_empty());
}

/// Whether this build follows every policy a join names.
pub fn follows(needs: &[String]) -> bool {
    needs.iter().all(|name| FOLLOWED.contains(&name.as_str()))
}

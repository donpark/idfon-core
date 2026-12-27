//! A group's shared state and the rule that merges two copies of it
//! (docs/chatrooms.md "Group state").
//!
//! No server holds a group: every member's device keeps a copy and sends the
//! whole of it (`IDFON-GROUP/2`) when it changes something. The state is a set
//! of facts: the name, the details, the photo, one per policy of its calls,
//! one per person who was ever in the group (in or out), and those of later
//! builds, which this one passes on ([`GroupState::more`]). Each fact has its
//! own stamp, a count and its author; a change stamps only the fact it
//! changes, one above the highest count its device has seen in the group.
//!
//! [`GroupState::merge`] keeps, fact by fact, the greater of two under one
//! total order: the higher count; for a person, out before in; then the
//! author; then the value's bytes. Taking a maximum does not care about
//! order or repeats, so devices that have seen the same states hold the same
//! group, and an old state can only lose.
//!
//! Pure: no clock, no I/O. The caller passes the ceiling ([`ceiling`]).

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};

/// The first line of a group state sent as a message.
pub const HEADER: &str = "IDFON-GROUP/2";
/// People a group can have had in all, in or out. Past it nobody new is
/// taken. Those with a whole card reach [`MAX_PEOPLE_BYTES`] first.
pub const MAX_PEOPLE: usize = 512;
/// The longest state sent or read, as message text.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
/// The largest group photo (base64 characters).
pub const MAX_PHOTO_BYTES: usize = 64 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_NAME_BYTES: usize = 256;
const MAX_REPO_BYTES: usize = 512;
const MAX_CARD_BYTES: usize = 8 * 1024;
/// The policies in all ([`facts_bytes`]). Every build in use has to agree:
/// one that allows fewer doesn't read the state of one that allows more.
const MAX_POLICIES_BYTES: usize = 8 * 1024;
/// The facts of later builds in all, for good like the policies' bound.
const MAX_MORE_BYTES: usize = 32 * 1024;
/// What the people of a state may take of it ([`people_bytes`]): the rest is
/// for the largest photo, name, details, policies and later facts. So
/// whatever was merged, a device can still send its copy, and every change
/// made to it: someone taken out, or its own leaving.
const MAX_PEOPLE_BYTES: usize = (MAX_TEXT_BYTES - HEADER.len() - PAYLOAD.len()) / 4 * 3
    - MAX_PHOTO_BYTES
    - MAX_POLICIES_BYTES
    - MAX_MORE_BYTES
    - 8 * 1024;
const PAYLOAD: &str = "\npayload=";

/// The highest count a fact may have at `unix_secs`: it grows with time, so
/// nobody can stamp a fact so high that no later change can pass it. A fact
/// above it is not taken (and is offered again with the next state). Honest
/// counts start at 1 and go up by one a change, far below it.
pub const fn ceiling(unix_secs: u64) -> u64 {
    (unix_secs.saturating_add(86_400)).saturating_mul(1024)
}

/// Who wrote a fact, and its place in the order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub struct Stamp {
    pub n: u64,
    /// The author's account id; empty for a fact made from a room that
    /// predates group state ([`GroupState::seeded`]).
    pub by: String,
}

/// The name, the details, the photo or a policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Fact<T> {
    #[serde(flatten)]
    pub stamp: Stamp,
    pub v: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Details {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// How to reach a member who isn't a contact: what their own card says. The
/// greater card wins, by `n`, then by its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Card {
    /// How often the person themself restated it; 0: what whoever added
    /// them knew (never a name: only the person says what they are called). Its own order, apart from in or out: a new address or name
    /// never puts back someone taken out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub n: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
}

/// One person who is or was in the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    #[serde(flatten)]
    pub stamp: Stamp,
    #[serde(rename = "in")]
    pub is_in: bool,
    #[serde(default)]
    pub card: Card,
}

/// What a merge or a local change did, for the timeline ("Ann removed Bob").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    Added { member: String, by: String },
    Removed { member: String, by: String },
    Left { member: String },
    Renamed { name: Option<String>, by: String },
    Details { by: String },
    Photo { by: String, removed: bool },
    Policy { key: String, by: String },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("the group has had too many people")]
    Full,
    #[error("the group is too large to send")]
    TooLarge,
    #[error("a name, id or photo is too long")]
    TooLong,
}

/// One device's copy of a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GroupState {
    pub id: String,
    #[serde(default)]
    pub name: Fact<Option<String>>,
    #[serde(default)]
    pub details: Fact<Details>,
    /// A small square JPEG in base64; empty: none.
    #[serde(default)]
    pub photo: Fact<String>,
    /// What the group's calls follow (idfon-protocol `policy`), a fact each:
    /// whoever changes one can't undo another it hasn't heard of. A value is
    /// empty once cleared.
    #[serde(default, skip_serializing_if = "Facts::is_empty")]
    pub policies: Facts,
    /// What later builds say of the group, by name: kept, merged and passed
    /// on here without being understood. Whatever is added to a group from
    /// now on goes here, never beside the fields above or inside them: a
    /// build that doesn't know a field drops it. Text, so that every build
    /// writes the same bytes and digests agree; one that is taken back stays,
    /// empty.
    #[serde(default, skip_serializing_if = "Facts::is_empty")]
    pub more: Facts,
    /// By account id.
    #[serde(default)]
    pub people: BTreeMap<String, Person>,
}

/// Small facts by name.
pub type Facts = BTreeMap<String, Fact<String>>;

fn bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

impl<T: Serialize + Default + PartialEq> Fact<T> {
    /// Nothing said yet: the least of the order, whatever its bytes, so a
    /// state that holds only some facts ([`GroupState::only`]) takes none
    /// of the others away.
    fn is_unset(&self) -> bool {
        self.stamp == Stamp::default() && self.v == T::default()
    }

    fn beats(&self, other: &Self) -> bool {
        !self.is_unset()
            && (other.is_unset()
                || (self.stamp.n, &self.stamp.by, bytes(&self.v)) > (other.stamp.n, &other.stamp.by, bytes(&other.v)))
    }
}

impl Card {
    /// Whether it says how to reach them.
    fn reaches(&self) -> bool {
        self.endpoint_id.is_some() || self.device_set.is_some()
    }

    /// By `n`; then one that says how to reach them before one that
    /// doesn't (a device that never knew the address must not wipe it for
    /// everyone); then the bytes.
    fn beats(&self, other: &Self) -> bool {
        (self.n, self.reaches(), bytes(self)) > (other.n, other.reaches(), bytes(other))
    }
}

impl Person {
    /// In or out: the count, out before in, then the author.
    pub fn beats(&self, other: &Self) -> bool {
        (self.stamp.n, !self.is_in, &self.stamp.by) > (other.stamp.n, !other.is_in, &other.stamp.by)
    }
}

/// The most a person takes in a state, whoever changes their fact later: the
/// id, the card, and 192 bytes for the rest (an author's id is at most
/// [`MAX_ID_BYTES`]).
fn person_bytes(id: &str, card: &Card) -> usize {
    bytes(&id).len() + bytes(card).len() + MAX_ID_BYTES + 64
}

fn people_bytes(people: &BTreeMap<String, Person>) -> usize {
    people.iter().map(|(id, person)| person_bytes(id, &person.card)).sum()
}

/// The same for a policy or a later fact.
fn fact_bytes(key: &str, value: &str) -> usize {
    bytes(&key).len() + bytes(&value).len() + MAX_ID_BYTES + 64
}

fn facts_bytes(facts: &Facts) -> usize {
    facts.iter().map(|(key, fact)| fact_bytes(key, &fact.v)).sum()
}

/// Whether `fact` beats the one of its name in `held`, and fits there. Full,
/// those held stay, as with people ([`GroupState::merge`]).
fn takes(held: &Facts, key: &str, fact: &Fact<String>, most: usize) -> bool {
    let mine = held.get(key);
    let freed = mine.map_or(0, |mine| fact_bytes(key, &mine.v));
    fact.beats(mine.unwrap_or(&Fact::default())) && facts_bytes(held) - freed + fact_bytes(key, &fact.v) <= most
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl GroupState {
    /// A room from before group state, as facts at count 0 by nobody: any
    /// real change passes them, and two devices that seeded different copies
    /// agree after one exchange (everyone either listed is in; names differ
    /// by the order's last word).
    pub fn seeded(
        id: &str,
        name: Option<String>,
        details: Details,
        members: impl IntoIterator<Item = (String, Card)>,
    ) -> Self {
        let mut state = Self {
            id: id.into(),
            name: Fact {
                stamp: Stamp::default(),
                v: name,
            },
            details: Fact {
                stamp: Stamp::default(),
                v: details,
            },
            ..Self::default()
        };
        for (member, card) in members {
            state.people.insert(
                member,
                Person {
                    stamp: Stamp::default(),
                    is_in: true,
                    card,
                },
            );
        }
        state
    }

    /// The highest count in this copy.
    pub fn max_count(&self) -> u64 {
        let people = self.people.values().map(|person| person.stamp.n).max().unwrap_or(0);
        let facts = self.policies.values().chain(self.more.values());
        people
            .max(facts.map(|fact| fact.stamp.n).max().unwrap_or(0))
            .max(self.name.stamp.n)
            .max(self.details.stamp.n)
            .max(self.photo.stamp.n)
    }

    fn next(&self, by: &str) -> Stamp {
        Stamp {
            n: self.max_count().saturating_add(1),
            by: by.into(),
        }
    }

    pub fn is_in(&self, id: &str) -> bool {
        self.people.get(id).is_some_and(|person| person.is_in)
    }

    /// Said to be out (taken out or left); not the same as never heard of.
    pub fn is_out(&self, id: &str) -> bool {
        self.people.get(id).is_some_and(|person| !person.is_in)
    }

    /// Everyone in the group, by id.
    pub fn members(&self) -> impl Iterator<Item = &String> {
        self.people.iter().filter(|(_, person)| person.is_in).map(|(id, _)| id)
    }

    pub fn set_name(&mut self, by: &str, name: Option<String>) -> Result<Vec<Change>, Refused> {
        if name.as_ref().is_some_and(|name| name.len() > MAX_NAME_BYTES) {
            return Err(Refused::TooLong);
        }
        if self.name.v == name {
            return Ok(Vec::new());
        }
        self.name = Fact {
            stamp: self.next(by),
            v: name.clone(),
        };
        Ok(vec![Change::Renamed { name, by: by.into() }])
    }

    pub fn set_details(&mut self, by: &str, details: Details) -> Result<Vec<Change>, Refused> {
        if !fits_details(&details) {
            return Err(Refused::TooLong);
        }
        if self.details.v == details {
            return Ok(Vec::new());
        }
        self.details = Fact {
            stamp: self.next(by),
            v: details,
        };
        Ok(vec![Change::Details { by: by.into() }])
    }

    pub fn set_photo(&mut self, by: &str, photo: String) -> Result<Vec<Change>, Refused> {
        if !fits_photo(&photo) {
            return Err(Refused::TooLong);
        }
        if self.photo.v == photo {
            return Ok(Vec::new());
        }
        let removed = photo.is_empty();
        self.photo = Fact {
            stamp: self.next(by),
            v: photo,
        };
        Ok(vec![Change::Photo { by: by.into(), removed }])
    }

    /// The policies in force, key to value.
    pub fn policies(&self) -> BTreeMap<String, String> {
        let set = self.policies.iter().filter(|(_, fact)| !fact.v.is_empty());
        set.map(|(key, fact)| (key.clone(), fact.v.clone())).collect()
    }

    /// Changes these policies and no others. An empty value clears one.
    pub fn set_policies(&mut self, by: &str, changed: &BTreeMap<String, String>) -> Result<Vec<Change>, Refused> {
        let mut changes = Vec::new();
        for (key, value) in changed {
            let fact = Fact {
                stamp: self.next(by),
                v: value.clone(),
            };
            if !takes(&self.policies, key, &fact, MAX_POLICIES_BYTES) {
                return Err(Refused::TooLong);
            }
            changes.extend(self.take_policy(key, fact));
        }
        Ok(changes)
    }

    /// `fact` is what this copy says from now on. What changed, if anything.
    fn take_policy(&mut self, key: &str, fact: Fact<String>) -> Option<Change> {
        let held = self.policies.get(key).map_or("", |held| &held.v);
        let changed = (held != fact.v).then(|| Change::Policy {
            key: key.into(),
            by: fact.stamp.by.clone(),
        });
        self.policies.insert(key.into(), fact);
        changed
    }

    /// Drops the cards of people who are out, to make room. Such a card is
    /// read only when that person is added again, by someone who has it.
    /// Only a group at its bound does this: a card gone from one copy alone
    /// leaves the digests different.
    fn drop_cards_of_out(&mut self) {
        for person in self.people.values_mut().filter(|person| !person.is_in) {
            person.card = Card::default();
        }
    }

    /// Whether the people fit with `card` as `id`'s, once room is made. A
    /// card no larger than the one it replaces always does.
    fn make_room(&mut self, id: &str, card: &Card) -> bool {
        let fits = |state: &Self| {
            let people = people_bytes(&state.people);
            let had = state.people.get(id).map_or(0, |was| person_bytes(id, &was.card));
            people - had + person_bytes(id, card) <= people.max(MAX_PEOPLE_BYTES)
        };
        if !fits(self) {
            self.drop_cards_of_out();
        }
        fits(self)
    }

    /// `by` adds `member`. Someone already in keeps their fact.
    pub fn put_in(&mut self, by: &str, member: &str, card: Card) -> Result<Vec<Change>, Refused> {
        if self.is_in(member) {
            return Ok(Vec::new());
        }
        if !fits_id(member) || bytes(&card).len() > MAX_CARD_BYTES {
            return Err(Refused::TooLong);
        }
        if self.people.len() >= MAX_PEOPLE && !self.people.contains_key(member) {
            return Err(Refused::Full);
        }
        // What they said of themselves outlasts what an adder knows.
        let said = self
            .people
            .get(member)
            .map(|was| was.card.clone())
            .filter(|was| was.n > 0);
        let person = Person {
            stamp: self.next(by),
            is_in: true,
            card: said.unwrap_or(card),
        };
        if !self.make_room(member, &person.card) {
            return Err(Refused::TooLarge);
        }
        self.people.insert(member.into(), person);
        Ok(vec![Change::Added {
            member: member.into(),
            by: by.into(),
        }])
    }

    /// `member` restates their own card (a new name, address or devices):
    /// one above the card they had. False when nothing differs, or the card
    /// is larger and the group has no room for it.
    pub fn restate_card(&mut self, member: &str, mut card: Card) -> bool {
        let Some(said) = self.people.get(member).map(|person| &person.card) else {
            return false;
        };
        card.n = said.n;
        if *said == card || bytes(&card).len() > MAX_CARD_BYTES {
            return false;
        }
        card.n = said.n.saturating_add(1);
        if !self.make_room(member, &card) {
            return false;
        }
        if let Some(person) = self.people.get_mut(member) {
            person.card = card;
        }
        true
    }

    /// `by` takes `member` out, or leaves (`by == member`).
    pub fn take_out(&mut self, by: &str, member: &str) -> Vec<Change> {
        if !self.is_in(member) {
            return Vec::new();
        }
        let stamp = self.next(by);
        if let Some(person) = self.people.get_mut(member) {
            person.stamp = stamp;
            person.is_in = false;
        }
        vec![gone(member, by)]
    }

    /// Whether `theirs` puts `me` back in a group this device is out of:
    /// it says in, above the fact this device went out by (`left`).
    pub fn brings_back(theirs: &Self, me: &str, left: Option<&Person>) -> bool {
        theirs
            .people
            .get(me)
            .is_some_and(|person| person.is_in && left.is_none_or(|left| person.beats(left)))
    }

    /// Whether this copy can no longer vouch for `me` being in: whoever
    /// added `me` is out of the group, and a member (the sender of `theirs`,
    /// already merged here) has `me` as out, so never heard of it. Members
    /// don't take a state from someone they have as out: nobody would ever
    /// hear it from `me`. This device then leaves, which everyone who did
    /// hear takes; any member can add it again.
    pub fn disowned(&self, me: &str, theirs: &Self) -> bool {
        self.people
            .get(me)
            .is_some_and(|mine| mine.is_in && theirs.is_out(me) && mine.stamp.by != me && !self.is_in(&mine.stamp.by))
    }

    /// A state that says one thing only: `person`'s fact. A device out of
    /// the group answers with its own when a member's state still lists it
    /// (its leaving never arrived there).
    pub fn only(id: &str, member: &str, person: Person) -> Self {
        let mut state = Self {
            id: id.into(),
            ..Self::default()
        };
        state.people.insert(member.into(), person);
        state
    }

    /// How much more the people would take with all of `theirs` taken in.
    fn news_bytes(&self, theirs: &Self) -> usize {
        let more = |(id, person): (&String, &Person)| match self.people.get(id) {
            None => person_bytes(id, &person.card),
            Some(mine) if person.card.beats(&mine.card) => {
                bytes(&person.card).len().saturating_sub(bytes(&mine.card).len())
            }
            Some(_) => 0,
        };
        theirs.people.iter().map(more).sum()
    }

    /// Takes in `theirs`: per fact, the greater one. A fact above `ceiling`
    /// is left where it is. Returns what changed here.
    pub fn merge(&mut self, theirs: &Self, ceiling: u64) -> Vec<Change> {
        let mut changes = Vec::new();
        if theirs.id != self.id {
            return changes;
        }
        if theirs.name.stamp.n <= ceiling && theirs.name.beats(&self.name) {
            if theirs.name.v != self.name.v {
                changes.push(Change::Renamed {
                    name: theirs.name.v.clone(),
                    by: theirs.name.stamp.by.clone(),
                });
            }
            self.name = theirs.name.clone();
        }
        if theirs.details.stamp.n <= ceiling && theirs.details.beats(&self.details) {
            if theirs.details.v != self.details.v {
                changes.push(Change::Details {
                    by: theirs.details.stamp.by.clone(),
                });
            }
            self.details = theirs.details.clone();
        }
        if theirs.photo.stamp.n <= ceiling && theirs.photo.beats(&self.photo) {
            if theirs.photo.v != self.photo.v {
                changes.push(Change::Photo {
                    by: theirs.photo.stamp.by.clone(),
                    removed: theirs.photo.v.is_empty(),
                });
            }
            self.photo = theirs.photo.clone();
        }
        // Twice: one may fit only once a shorter one, later by name, is in.
        for (key, fact) in theirs.policies.iter().chain(&theirs.policies) {
            if fact.stamp.n <= ceiling && takes(&self.policies, key, fact, MAX_POLICIES_BYTES) {
                changes.extend(self.take_policy(key, fact.clone()));
            }
        }
        for (key, fact) in theirs.more.iter().chain(&theirs.more) {
            if fact.stamp.n <= ceiling && takes(&self.more, key, fact, MAX_MORE_BYTES) {
                self.more.insert(key.clone(), fact.clone());
            }
        }
        // Near the bound the cards of people who are out make room, theirs too.
        let tight = people_bytes(&self.people) + self.news_bytes(theirs) > MAX_PEOPLE_BYTES;
        if tight {
            self.drop_cards_of_out();
        }
        let mut people = people_bytes(&self.people);
        let no_card = Card::default();
        for (id, person) in &theirs.people {
            let newest = self.people.get(id).filter(|mine| !person.beats(mine)).unwrap_or(person);
            let card = if tight && !newest.is_in { &no_card } else { &person.card };
            let Some(mine) = self.people.get_mut(id) else {
                // Full: whoever is held stays, and nobody new comes. Any other
                // rule lets one state full of made-up people push real ones
                // out. (Two devices can then hold different people; the
                // digests say so, and that ends with an hourly answer.)
                let size = person_bytes(id, card);
                let fits = self.people.len() < MAX_PEOPLE && people + size <= MAX_PEOPLE_BYTES;
                if fits && person.stamp.n <= ceiling && person.card.n <= ceiling {
                    if person.is_in {
                        changes.push(Change::Added {
                            member: id.clone(),
                            by: person.stamp.by.clone(),
                        });
                    }
                    people += size;
                    let person = Person {
                        card: card.clone(),
                        ..person.clone()
                    };
                    self.people.insert(id.clone(), person);
                }
                continue;
            };
            if card.n <= ceiling && card.beats(&mine.card) {
                // A larger card is news only while there is room for it.
                let size = people - bytes(&mine.card).len() + bytes(card).len();
                if size <= people.max(MAX_PEOPLE_BYTES) {
                    people = size;
                    mine.card = card.clone();
                }
            }
            if person.stamp.n > ceiling || !person.beats(mine) {
                continue;
            }
            match (mine.is_in, person.is_in) {
                (false, true) => changes.push(Change::Added {
                    member: id.clone(),
                    by: person.stamp.by.clone(),
                }),
                (true, false) => changes.push(gone(id, &person.stamp.by)),
                _ => {}
            }
            mine.stamp = person.stamp.clone();
            mine.is_in = person.is_in;
        }
        changes
    }

    /// A short name for this exact copy: two devices whose digests match
    /// hold the same group.
    pub fn digest(&self) -> String {
        hex::encode(&blake3::hash(&bytes(self)).as_bytes()[..8])
    }

    /// As message text, or why it can't be sent.
    pub fn encode(&self) -> Result<String, Refused> {
        let text = format!("{HEADER}{PAYLOAD}{}", BASE64.encode(bytes(self)));
        if text.len() > MAX_TEXT_BYTES {
            return Err(Refused::TooLarge);
        }
        Ok(text)
    }

    /// Whether `text` is a group state, read or not.
    pub fn is_state(text: &str) -> bool {
        text.strip_prefix(HEADER).is_some_and(|rest| rest.starts_with('\n'))
    }

    /// Reads a state someone sent. `None`: not one, or past a bound.
    pub fn decode(text: &str) -> Option<Self> {
        if text.len() > MAX_TEXT_BYTES || !Self::is_state(text) {
            return None;
        }
        let payload = text.lines().find_map(|line| line.strip_prefix("payload="))?;
        let state: Self = serde_json::from_slice(&BASE64.decode(payload).ok()?).ok()?;
        state.fits().then_some(state)
    }

    fn fits(&self) -> bool {
        let stamps = [&self.name.stamp, &self.details.stamp, &self.photo.stamp];
        let facts = self.policies.values().chain(self.more.values());
        fits_id(&self.id)
            && stamps
                .into_iter()
                .chain(facts.map(|fact| &fact.stamp))
                .all(|stamp| fits_author(&stamp.by))
            && self.name.v.as_ref().is_none_or(|name| name.len() <= MAX_NAME_BYTES)
            && fits_details(&self.details.v)
            && fits_photo(&self.photo.v)
            && facts_bytes(&self.policies) <= MAX_POLICIES_BYTES
            && facts_bytes(&self.more) <= MAX_MORE_BYTES
            && self.people.len() <= MAX_PEOPLE
            && self.people.iter().all(|(id, person)| {
                fits_id(id) && fits_author(&person.stamp.by) && bytes(&person.card).len() <= MAX_CARD_BYTES
            })
    }
}

fn gone(member: &str, by: &str) -> Change {
    if member == by {
        Change::Left { member: member.into() }
    } else {
        Change::Removed {
            member: member.into(),
            by: by.into(),
        }
    }
}

/// As JSON: one full of escapes would take six times its length there. (An
/// id may have a space or an accent: a contact added by hand has the id that
/// was typed.)
fn fits_id(id: &str) -> bool {
    !id.is_empty() && bytes(&id).len() <= MAX_ID_BYTES + 2
}

fn fits_author(by: &str) -> bool {
    by.is_empty() || fits_id(by)
}

/// As JSON, for the same reason.
fn fits_photo(photo: &str) -> bool {
    photo.len() <= MAX_PHOTO_BYTES && bytes(&photo).len() <= MAX_PHOTO_BYTES + 2
}

fn fits_details(details: &Details) -> bool {
    details.kind.len() <= 32
        && details.icon.as_ref().is_none_or(|icon| icon.len() <= 64)
        && details.repo.as_ref().is_none_or(|repo| repo.len() <= MAX_REPO_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CEILING: u64 = ceiling(1_800_000_000);

    /// A small seeded generator (splitmix64): the same run every time.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    fn card(name: &str) -> Card {
        Card {
            name: Some(name.into()),
            ..Card::default()
        }
    }

    /// One device: its copy while it is in the group, and the fact it went
    /// out by once it isn't.
    #[derive(Default)]
    struct Device {
        copy: Option<GroupState>,
        left: Option<Person>,
    }

    impl Device {
        /// As the daemon takes a state: from someone in its copy; out of the
        /// group, only one that puts it back in. Out afterwards, it lets go.
        /// Returns its answer, if any: out of the group and still listed,
        /// the fact it went out by.
        fn receive(&mut self, me: &str, from: &str, state: &GroupState) -> Option<GroupState> {
            match &mut self.copy {
                Some(copy) => {
                    if !copy.is_in(from) {
                        return None;
                    }
                    copy.merge(state, CEILING);
                    if copy.disowned(me, state) {
                        copy.take_out(me, me);
                    }
                }
                None => {
                    if !GroupState::brings_back(state, me, self.left.as_ref()) {
                        let left = self.left.clone().filter(|_| state.is_in(me))?;
                        return Some(GroupState::only(&state.id, me, left));
                    }
                    let mut copy = GroupState {
                        id: state.id.clone(),
                        ..GroupState::default()
                    };
                    copy.merge(state, CEILING);
                    self.copy = Some(copy);
                }
            }
            self.settle(me);
            None
        }

        fn settle(&mut self, me: &str) {
            if self.copy.as_ref().is_some_and(|copy| !copy.is_in(me)) {
                self.left = self.copy.take().and_then(|copy| copy.people.get(me).cloned());
            }
        }
    }

    /// Random changes on 3 to 6 devices, with states delivered out of order,
    /// twice, late (an old state again) and, when `lossy`, not at all; now
    /// and then a fact stamped above the ceiling. Then every member sends
    /// its copy to everyone until nothing moves. Any two who hold the group
    /// and have each other in it must hold the same group; whoever holds it
    /// is in it; no count is above the ceiling. Returns how many runs ended
    /// with two holders apart, of how many with two holders at all.
    fn run(lossy: bool) -> (usize, usize) {
        let mut split = 0;
        let mut multi = 0;
        for seed in 0..1500u64 {
            let mut rng = Rng(seed);
            let count = 3 + rng.below(4);
            let ids: Vec<String> = (0..count).map(|index| format!("d{index}")).collect();
            let mut devices: Vec<Device> = ids.iter().map(|_| Device::default()).collect();
            let mut first = GroupState {
                id: "r".into(),
                ..GroupState::default()
            };
            for id in &ids {
                first.put_in("d0", id, card(id)).unwrap();
            }
            for device in &mut devices {
                device.copy = Some(first.clone());
            }
            // (to, from, state): on the wire, and everything ever sent.
            let mut wire: Vec<(usize, usize, GroupState)> = Vec::new();
            let mut sent: Vec<(usize, usize, GroupState)> = Vec::new();
            for _ in 0..60 {
                let at = rng.below(count);
                let me = ids[at].clone();
                if let Some(copy) = devices[at].copy.as_mut() {
                    let other = ids[rng.below(count)].clone();
                    let before = copy.clone();
                    match rng.below(10) {
                        0 => drop(copy.set_name(&me, Some(format!("name-{}", rng.below(5))))),
                        1 => drop(copy.set_photo(&me, format!("photo-{}", rng.below(3)))),
                        2 => {
                            let details = Details {
                                kind: "group".into(),
                                icon: Some(format!("i{}", rng.below(3))),
                                repo: None,
                            };
                            drop(copy.set_details(&me, details));
                        }
                        3 | 4 => drop(copy.put_in(&me, &other, card(&other))),
                        5 => drop(copy.take_out(&me, &other)),
                        8 => {
                            let value = ["", "a", "b"][rng.below(3)];
                            let policies = [(format!("p{}", rng.below(2)), value.into())].into();
                            drop(copy.set_policies(&me, &policies));
                        }
                        9 => {
                            let later = Fact {
                                stamp: copy.next(&me),
                                v: format!("v{}", rng.below(3)),
                            };
                            copy.more.insert(format!("m{}", rng.below(2)), later);
                        }
                        6 => drop(copy.restate_card(&me, card(&format!("{me}-{}", rng.below(4))))),
                        _ => drop(copy.take_out(&me, &me)),
                    }
                    let mut state = copy.clone();
                    // To everyone who was or is in it, the one taken out included.
                    let to: Vec<usize> = (0..count)
                        .filter(|&to| to != at && before.people.contains_key(&ids[to]))
                        .collect();
                    devices[at].settle(&me);
                    if rng.chance(5) {
                        // A stamp above the ceiling: never taken.
                        state.name = Fact {
                            stamp: Stamp {
                                n: CEILING + 1 + rng.next() % 9,
                                by: me.clone(),
                            },
                            v: Some("frozen".into()),
                        };
                    }
                    for to in to {
                        if lossy && rng.chance(25) {
                            continue;
                        }
                        wire.push((to, at, state.clone()));
                        if rng.chance(15) {
                            wire.push((to, at, state.clone()));
                        }
                    }
                }
                sent.extend(wire.iter().cloned());
                for _ in 0..rng.below(4) {
                    if wire.is_empty() {
                        break;
                    }
                    let (to, from, state) = wire.swap_remove(rng.below(wire.len()));
                    if let Some(answer) = devices[to].receive(&ids[to], &ids[from], &state) {
                        wire.push((from, to, answer));
                    }
                }
                if rng.chance(10) && !sent.is_empty() {
                    let (to, from, state) = sent[rng.below(sent.len())].clone();
                    devices[to].receive(&ids[to], &ids[from], &state);
                }
            }
            // Healed: what is left on the wire in any order, then every
            // member's copy to everyone it names, until nothing moves.
            while !wire.is_empty() {
                let (to, from, state) = wire.swap_remove(rng.below(wire.len()));
                devices[to].receive(&ids[to], &ids[from], &state);
            }
            for _ in 0..count * 3 {
                for from in 0..count {
                    let Some(state) = devices[from].copy.clone() else {
                        continue;
                    };
                    for to in 0..count {
                        if to == from || !state.people.contains_key(&ids[to]) {
                            continue;
                        }
                        if let Some(answer) = devices[to].receive(&ids[to], &ids[from], &state) {
                            devices[from].receive(&ids[from], &ids[to], &answer);
                        }
                    }
                }
            }
            // Equal, unless one has the other as out: it takes nothing from
            // them, so nothing can bring the two together.
            let holders: Vec<(usize, &GroupState)> = devices
                .iter()
                .enumerate()
                .filter_map(|(index, device)| Some((index, device.copy.as_ref()?)))
                .collect();
            for (at, copy) in &holders {
                assert!(
                    copy.is_in(&ids[*at]),
                    "seed {seed}: {} holds a group it is out of",
                    ids[*at]
                );
                assert!(
                    copy.max_count() <= CEILING,
                    "seed {seed}: a stamp above the ceiling was taken"
                );
                assert_ne!(copy.name.v.as_deref(), Some("frozen"), "seed {seed}");
                for (other, theirs) in &holders {
                    let estranged = copy.is_out(&ids[*other]) || theirs.is_out(&ids[*at]);
                    assert!(
                        estranged || copy == theirs,
                        "seed {seed}: {} and {} hold different groups",
                        ids[*at],
                        ids[*other]
                    );
                    assert!(estranged || copy.digest() == theirs.digest());
                }
            }
            split += usize::from(holders.iter().any(|(_, copy)| *copy != holders[0].1));
            multi += usize::from(holders.len() >= 2);
        }
        (split, multi)
    }

    /// The property, on 1500 seeded runs each way. Holders end apart only
    /// when one has the other as out and nobody both believe is left: two
    /// who took each other out at the same moment, or someone put back by a
    /// member who was taken out before anyone else heard of it. Counted, so
    /// a change that makes it common fails here.
    #[test]
    fn copies_end_equal_whatever_the_order_repeats_and_losses() {
        for lossy in [false, true] {
            let (apart, together) = run(lossy);
            assert!(together > 300, "the runs must end with groups to compare: {together}");
            assert!(
                apart * 30 < together,
                "lossy={lossy}: {apart} of {together} ended apart"
            );
        }
    }

    /// Someone who hasn't heard of a policy, or whose build is from before
    /// them all and drops them from its copy, takes none from the others,
    /// whatever they change next. And a group without any is, byte for byte,
    /// what those builds hold: they agree on its digest.
    #[test]
    fn who_does_not_know_a_policy_cannot_erase_it() {
        let mut new = GroupState::default();
        new.put_in("ann", "ann", card("ann")).unwrap();
        new.put_in("ann", "bob", card("bob")).unwrap();
        let mut json = serde_json::to_value(&new).unwrap();
        assert!(json.as_object_mut().unwrap().remove("policies").is_none());
        let mut old: GroupState = serde_json::from_value(json).unwrap();
        let policy = |key: &str, value: &str| BTreeMap::from([(key.to_owned(), value.to_owned())]);
        let mut unaware = new.clone();
        new.set_policies("ann", &policy("later", "x")).unwrap();
        old.set_photo("bob", "photo".into()).unwrap();
        new.merge(&old, CEILING);
        assert_eq!((new.policies(), new.photo.v.as_str()), (policy("later", "x"), "photo"));

        for value in ["empty", "never"] {
            unaware.set_policies("bob", &policy("close", value)).unwrap();
        }
        assert!(unaware.max_count() > new.max_count(), "bob's is the greater stamp");
        let mut merged = new.clone();
        merged.merge(&unaware, CEILING);
        unaware.merge(&new, CEILING);
        assert_eq!(merged.digest(), unaware.digest());
        assert_eq!(merged.policies().len(), 2);
        // Cleared, it stays so whoever still has it.
        merged.set_policies("ann", &policy("later", "")).unwrap();
        merged.merge(&new, CEILING);
        assert_eq!(merged.policies(), policy("close", "never"));
    }

    /// What a later build says reaches the others through this one, which
    /// doesn't know it: read, merged, changed elsewhere and sent on, to
    /// someone who had nothing as well.
    #[test]
    fn what_a_later_build_says_is_passed_on() {
        let mut later = GroupState {
            id: "r".into(),
            ..GroupState::default()
        };
        later.put_in("ann", "ann", card("ann")).unwrap();
        later.put_in("ann", "bob", card("bob")).unwrap();
        let mut ours = later.clone();
        let fact = Fact {
            stamp: later.next("ann"),
            v: r#"{"text":"Hi","at":1}"#.to_owned(),
        };
        later.more.insert("welcome".into(), fact.clone());
        let news = GroupState::decode(&later.encode().unwrap()).unwrap();
        assert_eq!(ours.merge(&news, CEILING), [], "nothing this build can tell of");
        assert_eq!(ours.digest(), later.digest());
        ours.set_name("bob", Some("Weekend".into())).unwrap();
        ours.put_in("bob", "cat", card("cat")).unwrap();
        let sent = GroupState::decode(&ours.encode().unwrap()).unwrap();
        let mut cat = GroupState {
            id: "r".into(),
            ..GroupState::default()
        };
        cat.merge(&sent, CEILING);
        assert_eq!(cat.more["welcome"], fact);
        // Someone from before it, or who never heard of it, takes it away
        // from nobody.
        cat.more.clear();
        ours.merge(&cat, CEILING);
        assert_eq!(ours.more["welcome"], fact);

        // Too much until another, later by name, is taken back.
        let long = |n: u64, length: usize| Fact {
            stamp: Stamp { n, by: "ann".into() },
            v: "x".repeat(length),
        };
        ours.more.insert("z".into(), long(100, MAX_MORE_BYTES * 2 / 3));
        cat.more.insert("a".into(), long(101, MAX_MORE_BYTES / 2));
        cat.more.insert("z".into(), long(102, 0));
        ours.merge(&cat, CEILING);
        assert_eq!(ours.more["a"], cat.more["a"]);
    }

    /// Put back by someone who is then taken out, before any other member
    /// heard of it: nobody would take it from this device, so it leaves.
    #[test]
    fn a_member_nobody_can_vouch_for_leaves() {
        let mut ann = GroupState {
            id: "r".into(),
            ..GroupState::default()
        };
        for id in ["ann", "bob", "cy"] {
            ann.put_in("ann", id, card(id)).unwrap();
        }
        ann.take_out("ann", "cy");
        let mut bob = ann.clone();
        bob.put_in("bob", "cy", card("cy")).unwrap();
        // Cy has only Bob's word; Ann takes Bob out without having heard it.
        let mut cy = bob.clone();
        ann.take_out("ann", "bob");
        assert!(!cy.disowned("cy", &ann), "Bob is still in, as far as Cy knows");
        cy.merge(&ann, CEILING);
        assert!(cy.is_in("cy") && cy.disowned("cy", &ann));
        // Out of the group, Cy answers a state that still lists it.
        let left = cy.take_out("cy", "cy");
        assert_eq!(left, [Change::Left { member: "cy".into() }]);
        let answer = GroupState::only("r", "cy", cy.people["cy"].clone());
        let before = bob.name.clone();
        bob.merge(&answer, CEILING);
        assert!(bob.is_out("cy"));
        assert_eq!(bob.name, before, "and says nothing else");
    }

    fn random_state(rng: &mut Rng) -> GroupState {
        let mut state = GroupState {
            id: "r".into(),
            ..GroupState::default()
        };
        // Few counts and authors, so equal stamps with different values happen.
        let stamp = |rng: &mut Rng| Stamp {
            n: rng.below(3) as u64,
            by: format!("a{}", rng.below(2)),
        };
        state.name = Fact {
            stamp: stamp(rng),
            v: rng.chance(80).then(|| format!("n{}", rng.below(3))),
        };
        state.photo = Fact {
            stamp: stamp(rng),
            v: format!("p{}", rng.below(3)),
        };
        state.details = Fact {
            stamp: stamp(rng),
            v: Details {
                kind: format!("k{}", rng.below(2)),
                icon: None,
                repo: None,
            },
        };
        for index in 0..4 {
            if rng.chance(70) {
                let mut person = Person {
                    stamp: stamp(rng),
                    is_in: rng.chance(60),
                    card: card(&format!("c{}", rng.below(2))),
                };
                person.card.n = rng.below(2) as u64;
                match rng.below(4) {
                    0 => {
                        person.card = Card {
                            n: person.card.n,
                            ..Card::default()
                        }
                    }
                    1 => person.card.endpoint_id = Some(format!("e{}", rng.below(2))),
                    _ => {}
                }
                state.people.insert(format!("p{index}"), person);
            }
        }
        state
    }

    /// The merge is a maximum: the order of two states, the grouping of
    /// three, and a repeat change nothing. Equal stamps with different
    /// values included.
    #[test]
    fn merging_is_the_same_in_any_order_grouping_or_repeat() {
        let mut rng = Rng(7);
        let merged = |a: &GroupState, b: &GroupState| {
            let mut out = a.clone();
            out.merge(b, CEILING);
            out
        };
        for _ in 0..3000 {
            let (a, b, c) = (random_state(&mut rng), random_state(&mut rng), random_state(&mut rng));
            assert_eq!(merged(&a, &b), merged(&b, &a));
            assert_eq!(merged(&merged(&a, &b), &c), merged(&a, &merged(&b, &c)));
            assert_eq!(merged(&merged(&a, &b), &b), merged(&a, &b));
            assert_eq!(merged(&a, &a), a);
        }
    }

    /// Full: a state with made-up people, however their ids sort, pushes
    /// out nobody who is held, in or out, and changes to those still count.
    #[test]
    fn past_the_cap_nobody_held_is_dropped() {
        let with = |prefix: &str, count: usize| {
            let members = (0..count).map(|index| (format!("{prefix}{index:04}"), Card::default()));
            GroupState::seeded("r", None, Details::default(), members)
        };
        let mut ours = with("m", 20);
        ours.take_out("m0000", "m0019");
        let real = ours.clone();
        let mut made_up = with("a", MAX_PEOPLE - 1);
        made_up.put_in("a0000", "m0000", Card::default()).unwrap();
        made_up.take_out("a0000", "m0005");
        let changes = ours.merge(&made_up, CEILING);
        assert_eq!(ours.people.len(), MAX_PEOPLE);
        assert!(real.people.keys().all(|id| ours.people.contains_key(id)));
        assert!(ours.is_in("m0018") && ours.is_out("m0019"));
        let added = changes
            .iter()
            .filter(|change| matches!(change, Change::Added { .. }))
            .count();
        assert_eq!(added, MAX_PEOPLE - real.people.len(), "only who came in is news");
        assert_eq!(ours.put_in("m0000", "zzz", Card::default()), Err(Refused::Full));
        ours.take_out("m0000", "m0018");
        assert!(ours.put_in("m0000", "m0018", Card::default()).is_ok());
    }

    /// Whatever a member sends, each state within its own bounds, a device
    /// can still send its copy: the photo changed, the member taken out, and
    /// its own leaving. One whose copy had grown past what can be sent could
    /// do none of them, for good.
    #[test]
    fn a_copy_can_always_be_sent() {
        idfon_stress::rounds("group-size", |rng| {
            let mut ours = GroupState {
                id: "r".into(),
                ..GroupState::default()
            };
            for id in ["ann", "bob", "mallory"] {
                ours.put_in("ann", id, card(id)).unwrap();
            }
            let by = rng.pick(&["m", "\"\"", "\u{1}", "é"]);
            let by = by.repeat(MAX_ID_BYTES / (bytes(&by).len() - 2));
            for turn in 0..4 {
                let mut theirs = GroupState {
                    id: "r".into(),
                    ..GroupState::default()
                };
                let filler = rng.pick(&["x", "\u{1}", "\"", "é"]);
                let long = |rng: &mut idfon_stress::Rng, most: usize| filler.repeat(rng.below(most / filler.len()));
                theirs.name = Fact {
                    stamp: theirs.next(&by),
                    v: Some(long(rng, MAX_NAME_BYTES)),
                };
                theirs.photo = Fact {
                    stamp: theirs.next(&by),
                    v: long(rng, MAX_PHOTO_BYTES),
                };
                for index in 0..rng.below(40) {
                    let policy = Fact {
                        stamp: theirs.next(&by),
                        v: long(rng, 100),
                    };
                    theirs.policies.insert(format!("p{turn}-{index}"), policy);
                }
                for index in 0..rng.below(9) {
                    let later = Fact {
                        stamp: theirs.next(&by),
                        v: long(rng, 5000),
                    };
                    theirs.more.insert(format!("m{turn}-{index}"), later);
                }
                let count = rng.below(MAX_PEOPLE);
                let each = 340_000 / (count + 1);
                for index in 0..count {
                    let id = match index {
                        0 => "bob".into(),
                        1 => "ann".into(),
                        _ => format!(
                            "{:x<64}{}",
                            rng.below(4) * MAX_PEOPLE + index,
                            "\"".repeat(rng.below(33))
                        ),
                    };
                    let mut card = card(&long(rng, each.clamp(8, 1300)));
                    card.n = turn;
                    let stamp = Stamp {
                        n: rng.below(9) as u64,
                        by: by.clone(),
                    };
                    theirs.people.insert(
                        id,
                        Person {
                            stamp,
                            is_in: rng.one_in(2),
                            card,
                        },
                    );
                }
                let Ok(text) = theirs.encode() else { continue };
                let Some(theirs) = GroupState::decode(&text) else {
                    continue;
                };
                ours.merge(&theirs, CEILING);
            }
            ours.encode().expect("a merged copy can be sent");
            drop(ours.put_in("ann", "dee", card(&"d".repeat(4000))));
            ours.restate_card("ann", card(&"a".repeat(4000)));
            ours.set_photo("ann", "p".repeat(MAX_PHOTO_BYTES)).unwrap();
            for index in 0..MAX_POLICIES_BYTES {
                let policy = [(format!("o{index}"), "o".into())].into();
                if ours.set_policies(&by, &policy).is_err() {
                    break;
                }
            }
            for id in ours.people.keys().cloned().collect::<Vec<_>>() {
                ours.take_out(&by, &id);
            }
            ours.encode().expect("and so can a changed one");
        });
    }

    /// In a group as large as can be sent, someone who is out takes no room
    /// from who comes next, and a member can still say a card no larger than
    /// the one they had.
    #[test]
    fn who_is_out_leaves_their_room_to_others() {
        let mut ours = GroupState::default();
        ours.put_in("ann", "ann", card("Ann")).unwrap();
        let known = || Card {
            endpoint_addr: Some("a".repeat(1000)),
            ..card("Bo")
        };
        let mut last = String::new();
        for index in 0..MAX_PEOPLE {
            let id = format!("m{index:03}");
            if ours.put_in("ann", &id, known()).is_err() {
                break;
            }
            last = id;
        }
        assert_eq!(ours.put_in("ann", "zed", known()), Err(Refused::TooLarge));
        // The same group on a device that merged before there was a bound.
        let mut older = ours.clone();
        older.people.get_mut("m000").unwrap().card.device_set = Some("d".repeat(4000));
        let said = |device_set: Option<String>| Card {
            name: None,
            device_set,
            ..known()
        };
        assert!(!older.clone().restate_card("m001", said(Some("d".repeat(500)))));
        assert!(older.restate_card("m001", said(None)));

        ours.take_out("ann", &last);
        let mut theirs = ours.clone();
        ours.put_in("ann", "zed", known()).expect("there is room again");
        ours.encode().unwrap();
        // It reaches someone whose copy is as full, and theirs brings back
        // no card that has gone.
        theirs.merge(&ours, CEILING);
        assert!(theirs.is_in("zed") && theirs.is_out(&last));
        ours.merge(&theirs, CEILING);
        assert_eq!(ours, theirs);
        assert_eq!(ours.put_in("ann", &last, known()), Err(Refused::TooLarge));
        ours.take_out("ann", "m005");
        ours.put_in("ann", &last, known()).unwrap();
        assert_eq!(ours.people[&last].card, known(), "added again by who knows them");
    }

    /// Removal against add at the same count: out. A newer add brings them
    /// back; an old state that still lists them does not.
    #[test]
    fn out_beats_in_until_someone_who_heard_adds_them_again() {
        let mut ann = GroupState {
            id: "r".into(),
            ..GroupState::default()
        };
        for id in ["ann", "bob", "cy"] {
            ann.put_in("ann", id, card(id)).unwrap();
        }
        let old = ann.clone();
        let mut bob = ann.clone();
        assert_eq!(
            ann.take_out("ann", "cy"),
            [Change::Removed {
                member: "cy".into(),
                by: "ann".into()
            }]
        );
        // Bob, who hasn't heard, renames: his copy still lists Cy.
        bob.set_name("bob", Some("Crew".into())).unwrap();
        ann.merge(&bob, CEILING);
        bob.merge(&ann, CEILING);
        assert_eq!(ann, bob);
        assert!(ann.is_out("cy") && ann.name.v.as_deref() == Some("Crew"));
        assert!(ann.merge(&old, CEILING).is_empty(), "an old state changes nothing");
        // Equal counts: Bob's add of Dee's fact against Ann's removal of it.
        let mut tie = ann.clone();
        ann.put_in("ann", "dee", card("dee")).unwrap();
        tie.people.insert(
            "dee".into(),
            Person {
                stamp: Stamp {
                    n: ann.max_count(),
                    by: "zed".into(),
                },
                is_in: false,
                card: Card::default(),
            },
        );
        ann.merge(&tie, CEILING);
        assert!(ann.is_out("dee"));
        assert_eq!(bob.put_in("bob", "cy", card("cy")).unwrap().len(), 1);
        ann.merge(&bob, CEILING);
        assert!(ann.is_in("cy"));
        // Cy's device, out since Ann's removal: only the newer "in" brings it back.
        let left = Person {
            stamp: Stamp { n: 4, by: "ann".into() },
            is_in: false,
            card: card("cy"),
        };
        assert!(!GroupState::brings_back(&old, "cy", Some(&left)));
        assert!(GroupState::brings_back(&ann, "cy", Some(&left)));
    }

    /// Rooms from before group state: two devices that listed different
    /// people and names end with one group, and a real change passes it.
    #[test]
    fn rooms_seeded_differently_end_as_one_group() {
        let seeded = |name: &str, members: &[&str]| {
            let members = members.iter().map(|id| ((*id).to_string(), Card::default()));
            GroupState::seeded("r", Some(name.into()), Details::default(), members)
        };
        let (mut ann, mut bob) = (
            seeded("Crew", &["ann", "bob"]),
            seeded("Sailing", &["ann", "bob", "cy"]),
        );
        let theirs = bob.clone();
        bob.merge(&ann, CEILING);
        ann.merge(&theirs, CEILING);
        assert_eq!(ann, bob);
        assert_eq!(ann.members().count(), 3);
        assert_eq!(ann.name.v.as_deref(), Some("Sailing"));
        ann.set_name("ann", Some("Regatta".into())).unwrap();
        bob.merge(&ann, CEILING);
        assert_eq!(bob.name.v.as_deref(), Some("Regatta"));
    }

    /// Two devices seed the same room and only one knows a member's
    /// address: it is kept, whichever way they merge.
    #[test]
    fn a_seed_without_an_address_does_not_wipe_one() {
        let knows = Card {
            endpoint_id: Some("e-cy".into()),
            endpoint_addr: Some("addr".into()),
            ..Card::default()
        };
        let seeded = |card: Card| GroupState::seeded("r", None, Details::default(), [("cy".to_string(), card)]);
        let (mut ann, mut bob) = (seeded(knows.clone()), seeded(Card::default()));
        let theirs = bob.clone();
        bob.merge(&ann, CEILING);
        ann.merge(&theirs, CEILING);
        assert_eq!(ann, bob);
        assert_eq!(ann.people["cy"].card, knows);
    }

    /// A state goes over the wire whole and comes back the same; one past a
    /// bound, or anything else, is not read.
    #[test]
    fn a_state_reads_back_and_a_hostile_one_is_not_read() {
        let mut state = GroupState {
            id: "r_1".into(),
            ..GroupState::default()
        };
        state.put_in("ann", "ann", card("Ann")).unwrap();
        // An id typed by hand.
        state.put_in("ann", "home café", card("Home")).unwrap();
        state.set_photo("ann", "abcd".into()).unwrap();
        let text = state.encode().unwrap();
        assert!(GroupState::is_state(&text));
        assert_eq!(GroupState::decode(&text), Some(state.clone()));
        assert_eq!(GroupState::decode("IDFON-GROUP/1\npayload=e30="), None);
        assert_eq!(GroupState::decode("IDFON-GROUP/2\npayload=!!"), None);
        let mut long = state.clone();
        long.name.v = Some("n".repeat(MAX_NAME_BYTES + 1));
        assert_eq!(
            GroupState::decode(&format!("{HEADER}\npayload={}", BASE64.encode(bytes(&long)))),
            None
        );
        assert_eq!(
            state.set_photo("ann", "p".repeat(MAX_PHOTO_BYTES + 1)),
            Err(Refused::TooLong)
        );
        idfon_stress::text("group-state", &[&text], |text| drop(GroupState::decode(text)));
    }
}

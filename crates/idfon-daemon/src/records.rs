//! The store's large collections (operations, events, grants), kept so a save
//! writes only the records that changed.
//!
//! [`Records`] holds each record behind an `Arc`. The last save keeps a clone
//! of every `Arc` it wrote ([`Row`]s), so a record nobody touched is still the
//! same allocation, and a record written through [`RecordMut`] is copied on
//! write (`Arc::make_mut`) and so is a new allocation. [`diff`] walks the two
//! lists comparing pointers, not contents: about 4000 records cost a few
//! microseconds, where comparing contents cost 0.19 ms and serializing all of
//! them 0.9 ms (a 1.7 MB store, 2026-12-19).
//!
//! The database keeps one row per record, ordered by `seq` (`records` in
//! `state.db`); [`diff`] keeps the rows in the collection's order, so loading
//! them back gives the same `Vec`.

use std::ops::{Deref, DerefMut, Index};
use std::sync::Arc;

/// A `Vec<T>` whose records are shared with the last save until written.
#[derive(Debug)]
pub(crate) struct Records<T>(Vec<Arc<T>>);

impl<T> Default for Records<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Clone for Records<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Clone> Records<T> {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn iter(&self) -> Iter<'_, T> {
        self.0.iter().map(|record| &**record)
    }

    /// Each record, copied only when written to.
    pub(crate) fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = RecordMut<'_, T>> + ExactSizeIterator {
        self.0.iter_mut().map(RecordMut)
    }

    pub(crate) fn first(&self) -> Option<&T> {
        self.0.first().map(|record| &**record)
    }

    pub(crate) fn last(&self) -> Option<&T> {
        self.0.last().map(|record| &**record)
    }

    pub(crate) fn get_mut(&mut self, index: usize) -> Option<RecordMut<'_, T>> {
        self.0.get_mut(index).map(RecordMut)
    }

    pub(crate) fn push(&mut self, record: T) {
        self.0.push(Arc::new(record));
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.0.retain(|record| keep(record));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn insert(&mut self, index: usize, record: T) {
        self.0.insert(index, Arc::new(record));
    }

    pub(crate) fn remove(&mut self, index: usize) -> T {
        Arc::unwrap_or_clone(self.0.remove(index))
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn remove_range(&mut self, range: impl std::ops::RangeBounds<usize>) {
        self.0.drain(range);
    }

    /// The shared records, for [`diff`].
    pub(crate) fn shared(&self) -> &[Arc<T>] {
        &self.0
    }

    /// Records read back from the database, shared with the rows that hold
    /// them.
    pub(crate) fn from_rows(rows: &[Row<T>]) -> Self {
        Self(rows.iter().map(|(_, record)| record.clone()).collect())
    }
}

impl<T> Index<usize> for Records<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        &self.0[index]
    }
}

/// [`Records::iter`]: a named type, so a borrow of the store it reads ends
/// where the iterator does (an opaque one may have drop glue).
pub(crate) type Iter<'a, T> = std::iter::Map<std::slice::Iter<'a, Arc<T>>, fn(&'a Arc<T>) -> &'a T>;

impl<'a, T: Clone> IntoIterator for &'a Records<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(|record| &**record)
    }
}

impl<T> FromIterator<T> for Records<T> {
    fn from_iter<I: IntoIterator<Item = T>>(records: I) -> Self {
        Self(records.into_iter().map(Arc::new).collect())
    }
}

impl<T> From<Vec<T>> for Records<T> {
    fn from(records: Vec<T>) -> Self {
        records.into_iter().collect()
    }
}

impl<T: serde::Serialize> serde::Serialize for Records<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|record| &**record))
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Records<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<T>::deserialize(deserializer).map(Self::from)
    }
}

/// One record of [`Records::iter_mut`]: reading shares it, writing copies it
/// first when the last save still holds it.
pub(crate) struct RecordMut<'a, T>(&'a mut Arc<T>);

impl<T> Deref for RecordMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
    }
}

impl<T: Clone> DerefMut for RecordMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(self.0)
    }
}

/// A record as the database holds it: its `seq` (the row's place in the
/// collection) and the record the save wrote.
pub(crate) type Row<T> = (i64, Arc<T>);

/// What a save writes for one collection, and the rows it leaves.
#[derive(Debug)]
pub(crate) struct Diff<T> {
    /// Rows to delete, by `seq`.
    pub(crate) delete: Vec<i64>,
    /// Rows to write (insert or replace), by `seq`.
    pub(crate) write: Vec<Row<T>>,
    /// The rows after the save: the collection, in order, each with its `seq`.
    pub(crate) rows: Vec<Row<T>>,
}

/// How far past a missing record [`diff`] looks for the next one it wrote
/// before taking the slot as changed: more than the history a trim drops at
/// once (`HISTORY_KEEP`).
const LOOKAHEAD: usize = 1100;

/// The rows that turn `rows` (what the last save wrote) into `now`.
///
/// Walks both in order. A record that is the same allocation keeps its row.
/// A written row that is gone from `now` (trimmed, removed) is deleted when
/// the record now in its place is a later written one. Otherwise the slot
/// holds a changed or new record and its row is rewritten. What is left of
/// `now` is appended with new `seq`s from `next_seq`. Kept and rewritten rows
/// keep their `seq`s in order and appended ones come after all of them, so
/// the rows in `seq` order are `now` in order, whatever happened to it: an
/// edit the walk doesn't recognize (a reorder, an insert at the front) costs
/// more rows, never a wrong store.
pub(crate) fn diff<T>(rows: &[Row<T>], now: &[Arc<T>], next_seq: &mut i64) -> Diff<T> {
    let mut diff = Diff {
        delete: Vec::new(),
        write: Vec::new(),
        rows: Vec::with_capacity(now.len()),
    };
    let (mut i, mut j) = (0, 0);
    while i < rows.len() && j < now.len() {
        let (seq, written) = &rows[i];
        if Arc::ptr_eq(written, &now[j]) {
            diff.rows.push((*seq, written.clone()));
            i += 1;
            j += 1;
            continue;
        }
        let later = rows[i + 1..]
            .iter()
            .take(LOOKAHEAD)
            .position(|(_, written)| Arc::ptr_eq(written, &now[j]));
        if let Some(skipped) = later {
            diff.delete.extend(rows[i..=i + skipped].iter().map(|(seq, _)| *seq));
            i += skipped + 1;
            continue;
        }
        diff.write.push((*seq, now[j].clone()));
        diff.rows.push((*seq, now[j].clone()));
        i += 1;
        j += 1;
    }
    diff.delete.extend(rows[i..].iter().map(|(seq, _)| *seq));
    for record in &now[j..] {
        let seq = *next_seq;
        *next_seq += 1;
        diff.write.push((seq, record.clone()));
        diff.rows.push((seq, record.clone()));
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A stand-in database: rows by `seq`.
    #[derive(Default)]
    struct Table(BTreeMap<i64, u32>);

    struct Saved {
        table: Table,
        rows: Vec<Row<u32>>,
        next_seq: i64,
    }

    impl Saved {
        fn new() -> Self {
            Self {
                table: Table::default(),
                rows: Vec::new(),
                next_seq: 1,
            }
        }

        /// Saves `records`; returns how many rows it deleted and wrote.
        fn save(&mut self, records: &Records<u32>) -> (usize, usize) {
            let diff = diff(&self.rows, records.shared(), &mut self.next_seq);
            for seq in &diff.delete {
                assert!(self.table.0.remove(seq).is_some(), "deletes a row that is there");
            }
            for (seq, record) in &diff.write {
                self.table.0.insert(*seq, **record);
            }
            let counts = (diff.delete.len(), diff.write.len());
            self.rows = diff.rows;
            let stored: Vec<u32> = self.table.0.values().copied().collect();
            let wanted: Vec<u32> = records.iter().copied().collect();
            assert_eq!(stored, wanted, "the rows in seq order are the records in order");
            assert_eq!(self.rows.len(), records.len());
            counts
        }
    }

    #[test]
    fn common_edits_write_only_what_changed() {
        let mut records: Records<u32> = (0..1000).collect();
        let mut saved = Saved::new();
        assert_eq!(saved.save(&records), (0, 1000), "the first save writes everything");
        assert_eq!(saved.save(&records), (0, 0), "nothing changed, nothing written");

        records.push(1000);
        assert_eq!(saved.save(&records), (0, 1), "an append");

        // the event log: the oldest goes as a new one comes
        records.remove_range(..1);
        records.push(1001);
        assert_eq!(saved.save(&records), (1, 1), "a trim and an append");

        // a status change in place
        *records.iter_mut().find(|record| **record == 500).unwrap() = 5000;
        assert_eq!(saved.save(&records), (0, 1), "one record changed");

        // reading through iter_mut copies nothing
        assert_eq!(records.iter_mut().filter(|record| **record > 900).count(), 102);
        assert_eq!(saved.save(&records), (0, 0), "reads write nothing");

        // history trimmed: finished ones go, pending ones stay, from the middle
        let before = records.len();
        records.retain(|record| record % 3 != 0 || *record > 800);
        let removed = before - records.len();
        assert!(removed > 200);
        assert_eq!(saved.save(&records), (removed, 0));

        let last = records.len() - 1;
        *records.get_mut(last).unwrap() += 1;
        assert_eq!(saved.save(&records), (0, 1));
    }

    #[test]
    fn any_edit_leaves_the_rows_in_order() {
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let mut records: Records<u32> = (0..50).collect();
        let mut saved = Saved::new();
        saved.save(&records);
        let mut value = 1000;
        for _ in 0..2000 {
            for _ in 0..1 + next() % 3 {
                value += 1;
                let len = records.len();
                match next() % 9 {
                    0 => records.push(value),
                    1 if len > 0 => {
                        let at = next() % len;
                        records.remove_range(at..=at);
                    }
                    2 if len > 0 => *records.get_mut(next() % len).unwrap() = value,
                    3 => records.0.insert(next() % (len + 1), Arc::new(value)),
                    4 if len > 0 => records.remove_range(next() % len..),
                    5 if len > 2 => records.remove_range(..next() % (len / 2)),
                    6 => records.retain(|record| record % 4 != (value % 4)),
                    7 if next() % 20 == 0 => records = (0..next() % 60).map(|n| n as u32 + value).collect(),
                    8 if len > 1 => {
                        // a reorder: the walk doesn't recognize it
                        let (a, b) = (next() % len, next() % len);
                        let (x, y) = (records[a], records[b]);
                        *records.get_mut(a).unwrap() = y;
                        *records.get_mut(b).unwrap() = x;
                    }
                    _ => records.push(value),
                }
            }
            saved.save(&records);
        }
    }

    #[test]
    fn a_copy_shares_records_and_writes_follow_the_copy() {
        let mut records: Records<String> = ["a", "b"].map(String::from).into_iter().collect();
        let kept = records.clone();
        records.iter_mut().next().unwrap().push('!');
        assert_eq!(kept.iter().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(records.iter().collect::<Vec<_>>(), ["a!", "b"]);
        assert!(Arc::ptr_eq(&kept.shared()[1], &records.shared()[1]));
        assert!(!Arc::ptr_eq(&kept.shared()[0], &records.shared()[0]));
    }
}

//! The store's events, and the signal that one was added.
//!
//! `event.wait` used to look for its event ten times a second, for every
//! waiter, for as long as the daemon ran: an app at rest or in a call woke
//! its phone 30 to 40 times a second to find nothing. Adding an event now
//! wakes the waiters. The signal is part of the collection, so a new place
//! that adds events can't forget it: [`EventLog::push`] is the only way in.

use std::ops::Deref;
use std::sync::Arc;

use idfon_protocol::Event;
use tokio::sync::Notify;

use crate::records::{RecordMut, Records, Row};

/// The events in cursor order. Reads go to the [`Records`] behind it.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct EventLog {
    records: Records<Event>,
    #[serde(skip)]
    added: Arc<Notify>,
}

impl EventLog {
    /// Adds `event` and wakes everyone waiting for one.
    pub(crate) fn push(&mut self, event: Event) {
        self.records.push(event);
        self.added.notify_waiters();
    }

    /// Rings at each [`EventLog::push`]. It wakes only who already listens:
    /// take `notified()` before looking for the event, then wait on it.
    pub(crate) fn added(&self) -> Arc<Notify> {
        Arc::clone(&self.added)
    }

    pub(crate) fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = RecordMut<'_, Event>> + ExactSizeIterator {
        self.records.iter_mut()
    }

    pub(crate) fn remove_range(&mut self, range: impl std::ops::RangeBounds<usize>) {
        self.records.remove_range(range);
    }

    /// Events read back from the database ([`Records::from_rows`]).
    pub(crate) fn from_rows(rows: &[Row<Event>]) -> Self {
        Records::from_rows(rows).into()
    }
}

impl Deref for EventLog {
    type Target = Records<Event>;

    fn deref(&self) -> &Records<Event> {
        &self.records
    }
}

impl From<Records<Event>> for EventLog {
    fn from(records: Records<Event>) -> Self {
        Self {
            records,
            added: Arc::default(),
        }
    }
}

#[cfg(test)]
impl From<Vec<Event>> for EventLog {
    fn from(events: Vec<Event>) -> Self {
        Records::from(events).into()
    }
}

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

/// Events kept, the newest.
pub(crate) const EVENT_RETENTION: usize = 1000;
/// What they may hold together, about (honest logs hold a few megabytes). By
/// their number alone, a thousand of a contact's largest messages were a
/// gigabyte in memory and in `state.db`, read back at every start.
const EVENT_LOG_BYTES: usize = 32 * 1024 * 1024;

/// The events in cursor order. Reads go to the [`Records`] behind it.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct EventLog {
    records: Records<Event>,
    /// What the records hold, about ([`weight`]).
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    added: Arc<Notify>,
    /// Events added since the start.
    #[serde(skip)]
    pushes: u64,
}

impl EventLog {
    /// Adds `event` and wakes everyone waiting for one.
    pub(crate) fn push(&mut self, event: Event) {
        self.bytes += weight(&event.data);
        self.records.push(event);
        self.pushes += 1;
        self.added.notify_waiters();
    }

    /// Tells whether one was added meanwhile.
    pub(crate) fn pushes(&self) -> u64 {
        self.pushes
    }

    /// Rings at each [`EventLog::push`]. It wakes only who already listens:
    /// take `notified()` before looking for the event, then wait on it.
    pub(crate) fn added(&self) -> Arc<Notify> {
        Arc::clone(&self.added)
    }

    /// To change anything but `data`, whose weight is counted at the push.
    pub(crate) fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = RecordMut<'_, Event>> + ExactSizeIterator {
        self.records.iter_mut()
    }

    /// Drops the oldest past [`EVENT_RETENTION`] and [`EVENT_LOG_BYTES`]; the
    /// newest always stays.
    pub(crate) fn trim(&mut self) {
        let mut excess = self.records.len().saturating_sub(EVENT_RETENTION);
        let mut bytes = self.bytes;
        for (index, event) in self.records.iter().enumerate() {
            let past = index < excess || bytes > EVENT_LOG_BYTES;
            if !past || index + 1 == self.records.len() {
                break;
            }
            bytes = bytes.saturating_sub(weight(&event.data));
            excess = excess.max(index + 1);
        }
        self.bytes = bytes;
        self.records.remove_range(..excess);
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
            bytes: records.iter().map(|event| weight(&event.data)).sum(),
            records,
            added: Arc::default(),
            pushes: 0,
        }
    }
}

/// About what `value` holds: its strings, and a little for each value.
fn weight(value: &serde_json::Value) -> usize {
    16 + match value {
        serde_json::Value::String(text) => text.len(),
        serde_json::Value::Array(items) => items.iter().map(weight).sum(),
        serde_json::Value::Object(fields) => fields.iter().map(|(key, value)| key.len() + weight(value)).sum(),
        _ => 0,
    }
}

#[cfg(test)]
impl From<Vec<Event>> for EventLog {
    fn from(events: Vec<Event>) -> Self {
        Records::from(events).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Large events push out the oldest before there are a thousand of them;
    /// small ones go by their number, and what is left is counted right.
    #[test]
    fn a_log_of_large_events_is_bounded() {
        let event = |n: usize, text: usize| Event {
            event_id: n.to_string(),
            cursor: format!("cur_{n:020}"),
            r#type: "message.received".into(),
            timestamp: "0".into(),
            identity: "default".into(),
            data: serde_json::json!({"text": "x".repeat(text)}),
        };
        let mut log = EventLog::default();
        for n in 0..70 {
            log.push(event(n, 1024 * 1024));
            log.trim();
        }
        assert_eq!(log.len(), EVENT_LOG_BYTES / (1024 * 1024) - 1);
        assert_eq!(log.last().unwrap().event_id, "69");
        for n in 70..EVENT_RETENTION + 200 {
            log.push(event(n, 10));
            log.trim();
        }
        assert_eq!(log.len(), EVENT_RETENTION);
        assert_eq!(log.bytes, log.iter().map(|event| weight(&event.data)).sum::<usize>());
        // One larger than the whole log may be still arrives.
        log.push(event(0, EVENT_LOG_BYTES + 1));
        log.trim();
        assert_eq!(log.len(), 1);
    }
}

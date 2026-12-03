// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Events: kernel objects that the services signal, and that the process
//! waits for with svcWaitSynchronization through a readable event handle.
//! An event stays signaled until the process resets it with svcResetSignal
//! or a service clears it, so a signal wakes each thread that waits for
//! it.

use std::collections::BTreeMap;

/// An event of the services.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(pub u32);

/// The events of the process.
#[derive(Debug, Default)]
pub struct Events {
    /// Each event, with true while it is signaled.
    signaled: BTreeMap<EventId, bool>,
    /// The events that became signaled since the kernel last woke their
    /// waiting threads.
    newly_signaled: Vec<EventId>,
    /// What created each event that has a label: the service and the
    /// command, for reports.
    labels: BTreeMap<EventId, String>,
}

impl Events {
    /// A new event that is not signaled.
    /// Notes what created `id`, for reports.
    pub fn set_label(&mut self, id: EventId, label: String) {
        self.labels.insert(id, label);
    }

    /// What created `id`, if it has a label.
    pub fn label(&self, id: EventId) -> Option<&str> {
        self.labels.get(&id).map(String::as_str)
    }

    pub fn create(&mut self) -> EventId {
        let id = EventId(self.signaled.len() as u32);
        self.signaled.insert(id, false);
        id
    }

    /// Signals `id`.
    pub fn signal(&mut self, id: EventId) {
        let signaled = self.signaled.get_mut(&id).expect("the event exists");
        if !*signaled {
            *signaled = true;
            self.newly_signaled.push(id);
        }
    }

    pub fn is_signaled(&self, id: EventId) -> bool {
        self.signaled[&id]
    }

    /// Clears `id`, and tells if it was signaled.
    pub fn reset(&mut self, id: EventId) -> bool {
        std::mem::replace(self.signaled.get_mut(&id).expect("the event exists"), false)
    }

    /// The events that became signaled since the last call.
    pub fn take_newly_signaled(&mut self) -> Vec<EventId> {
        std::mem::take(&mut self.newly_signaled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_stays_signaled_until_a_reset() {
        let mut events = Events::default();
        let first = events.create();
        let second = events.create();
        assert_ne!(first, second);
        assert!(!events.is_signaled(first));
        events.signal(first);
        events.signal(first);
        assert!(events.is_signaled(first));
        assert_eq!(events.take_newly_signaled(), [first]);
        assert!(events.take_newly_signaled().is_empty());
        assert!(events.reset(first));
        assert!(!events.reset(first));
        assert!(!events.is_signaled(second));
    }
}

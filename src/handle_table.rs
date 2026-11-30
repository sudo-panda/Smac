// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The handle table of a process: the kernel objects that the process can
//! name with a handle.
//!
//! Smac gives handles in order from 1: the main thread has
//! `MAIN_THREAD_HANDLE`, the first handle, and each new object gets the
//! next one. Handle 0 is invalid, and the pseudo-handles 0xffff8000 and
//! 0xffff8001 are never in the table.

use std::collections::BTreeMap;

use crate::loader::MAIN_THREAD_HANDLE;
use crate::service::Session;

/// A kernel object.
pub enum Object {
    /// The main thread.
    Thread,
    /// The client end of a session. `None` after the server closed the
    /// session.
    Session(Option<Box<dyn Session>>),
}

/// The handles of a process.
pub struct HandleTable {
    next: u32,
    objects: BTreeMap<u32, Object>,
}

impl HandleTable {
    /// A table with the main thread.
    pub fn new() -> HandleTable {
        let first = MAIN_THREAD_HANDLE as u32;
        HandleTable {
            next: first + 1,
            objects: BTreeMap::from([(first, Object::Thread)]),
        }
    }

    /// Adds `object` and gives its handle.
    pub fn add(&mut self, object: Object) -> u32 {
        let handle = self.next;
        self.next += 1;
        self.objects.insert(handle, object);
        handle
    }

    pub fn get_mut(&mut self, handle: u32) -> Option<&mut Object> {
        self.objects.get_mut(&handle)
    }

    /// Removes `handle`. False if the table does not have it.
    pub fn close(&mut self, handle: u32) -> bool {
        self.objects.remove(&handle).is_some()
    }
}

impl Default for HandleTable {
    fn default() -> HandleTable {
        HandleTable::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sm::Sm;

    #[test]
    fn the_main_thread_has_the_first_handle() {
        let mut table = HandleTable::new();
        assert!(matches!(table.get_mut(1), Some(Object::Thread)));
        assert!(table.get_mut(0).is_none());
    }

    #[test]
    fn new_objects_get_the_next_handles() {
        let mut table = HandleTable::new();
        let first = table.add(Object::Session(Some(Box::new(Sm::default()))));
        let second = table.add(Object::Session(None));
        assert_eq!((first, second), (2, 3));
        assert!(matches!(table.get_mut(2), Some(Object::Session(Some(_)))));
    }

    #[test]
    fn close_removes_a_handle_once() {
        let mut table = HandleTable::new();
        let handle = table.add(Object::Session(None));
        assert!(table.close(handle));
        assert!(!table.close(handle));
        assert!(table.get_mut(handle).is_none());
        // A closed handle is not given again.
        assert_eq!(table.add(Object::Session(None)), handle + 1);
    }
}

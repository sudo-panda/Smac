// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The handle table of a process: the kernel objects that the process can
//! name with a handle.
//!
//! Smac gives handles in order from 1: the main thread has
//! `MAIN_THREAD_HANDLE`, the first handle, and each new object gets the
//! next one. Handle 0 is invalid, and the pseudo-handles 0xffff8000 and
//! 0xffff8001 are never in the table. The table holds at most `SIZE`
//! objects.

use std::collections::BTreeMap;

use crate::event::EventId;
use crate::loader::MAIN_THREAD_HANDLE;
use crate::scheduler::ThreadId;
use crate::sessions::SessionId;
use crate::shared_memory::SharedMemory;

/// A kernel object.
pub enum Object {
    /// A thread.
    Thread(ThreadId),
    /// A client handle of a session (`crate::sessions`).
    Session(SessionId),
    SharedMemory(SharedMemory),
    /// A transfer memory: `size` bytes at `address` of the process, locked
    /// while the handle is open, or for the life of the process if a
    /// service keeps it (`kept`).
    TransferMemory {
        address: u64,
        size: u64,
        kept: bool,
    },
    /// The readable side of an event of the services.
    ReadableEvent(EventId),
    /// The writable side of an event of the services, which the client
    /// signals.
    WritableEvent(EventId),
}

/// The number of objects that a handle table holds: the size that Ryujinx
/// gives a process that does not ask for one (KHandleTable.cs).
pub const SIZE: usize = 1024;

/// The handles of a process.
pub struct HandleTable {
    next: u32,
    objects: BTreeMap<u32, Object>,
}

impl HandleTable {
    /// A table with the main thread, `main_thread`.
    pub fn new(main_thread: ThreadId) -> HandleTable {
        let first = MAIN_THREAD_HANDLE as u32;
        HandleTable {
            next: first + 1,
            objects: BTreeMap::from([(first, Object::Thread(main_thread))]),
        }
    }

    /// Adds `object` and gives its handle, or `None` if the table is full.
    pub fn add(&mut self, object: Object) -> Option<u32> {
        if self.objects.len() == SIZE {
            return None;
        }
        let handle = self.next;
        self.next += 1;
        self.objects.insert(handle, object);
        Some(handle)
    }

    pub fn get_mut(&mut self, handle: u32) -> Option<&mut Object> {
        self.objects.get_mut(&handle)
    }

    /// The thread of `handle`, if `handle` names a thread.
    pub fn thread(&self, handle: u32) -> Option<ThreadId> {
        match self.objects.get(&handle) {
            Some(&Object::Thread(id)) => Some(id),
            _ => None,
        }
    }

    /// The event of `handle`, if `handle` names a readable event.
    pub fn readable_event(&self, handle: u32) -> Option<EventId> {
        match self.objects.get(&handle) {
            Some(&Object::ReadableEvent(id)) => Some(id),
            _ => None,
        }
    }

    /// The event of `handle`, if `handle` names a writable event.
    pub fn writable_event(&self, handle: u32) -> Option<EventId> {
        match self.objects.get(&handle) {
            Some(&Object::WritableEvent(id)) => Some(id),
            _ => None,
        }
    }

    /// The address and the size of the transfer memory of `handle`, if
    /// `handle` names transfer memory.
    pub fn transfer_memory(&self, handle: u32) -> Option<(u64, u64)> {
        match self.objects.get(&handle) {
            Some(&Object::TransferMemory { address, size, .. }) => Some((address, size)),
            _ => None,
        }
    }

    /// Marks the transfer memory of `handle` as kept by a service. False if
    /// `handle` names no transfer memory.
    pub fn keep_transfer_memory(&mut self, handle: u32) -> bool {
        match self.objects.get_mut(&handle) {
            Some(Object::TransferMemory { kept, .. }) => {
                *kept = true;
                true
            }
            _ => false,
        }
    }

    /// The shared memory of `handle`, if `handle` names shared memory.
    pub fn shared_memory(&self, handle: u32) -> Option<SharedMemory> {
        match self.objects.get(&handle) {
            Some(&Object::SharedMemory(shared)) => Some(shared),
            _ => None,
        }
    }

    /// Removes `handle`, and gives its object. `None` if the table does not
    /// have it.
    pub fn close(&mut self, handle: u32) -> Option<Object> {
        self.objects.remove(&handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_thread_has_the_first_handle() {
        let mut table = HandleTable::new(ThreadId(1));
        assert!(matches!(
            table.get_mut(1),
            Some(Object::Thread(ThreadId(1)))
        ));
        assert!(table.get_mut(0).is_none());
        assert_eq!(table.thread(1), Some(ThreadId(1)));
        let session = table.add(Object::Session(SessionId(0))).unwrap();
        assert_eq!(table.thread(session), None);
    }

    #[test]
    fn new_objects_get_the_next_handles() {
        let mut table = HandleTable::new(ThreadId(1));
        let first = table.add(Object::Session(SessionId(7)));
        let second = table.add(Object::Session(SessionId(0)));
        assert_eq!((first, second), (Some(2), Some(3)));
        assert!(matches!(
            table.get_mut(2),
            Some(Object::Session(SessionId(7)))
        ));
    }

    /// Transfer memory gives its address and size, and the writable side
    /// of an event is not its readable side.
    #[test]
    fn handles_give_transfer_memory_and_events_by_kind() {
        let mut table = HandleTable::new(ThreadId(1));
        let memory = table
            .add(Object::TransferMemory {
                address: 0x1000,
                size: 0x2000,
                kept: false,
            })
            .unwrap();
        assert!(table.keep_transfer_memory(memory));
        let writable = table.add(Object::WritableEvent(EventId(3))).unwrap();
        let readable = table.add(Object::ReadableEvent(EventId(3))).unwrap();
        assert_eq!(table.transfer_memory(memory), Some((0x1000, 0x2000)));
        assert_eq!(table.transfer_memory(readable), None);
        assert!(!table.keep_transfer_memory(readable));
        assert!(matches!(
            table.get_mut(memory),
            Some(Object::TransferMemory { kept: true, .. })
        ));
        assert_eq!(table.readable_event(writable), None);
        assert_eq!(table.writable_event(writable), Some(EventId(3)));
        assert_eq!(table.writable_event(readable), None);
        assert_eq!(table.readable_event(readable), Some(EventId(3)));
    }

    #[test]
    fn close_removes_a_handle_once() {
        let mut table = HandleTable::new(ThreadId(1));
        let handle = table.add(Object::Session(SessionId(0))).unwrap();
        assert!(table.close(handle).is_some());
        assert!(table.close(handle).is_none());
        assert!(table.get_mut(handle).is_none());
        // A closed handle is not given again.
        assert_eq!(table.add(Object::Session(SessionId(0))), Some(handle + 1));
    }

    #[test]
    fn a_full_table_gives_no_handle_until_a_close() {
        let mut table = HandleTable::new(ThreadId(1));
        // The main thread is the first of the 1024 objects.
        for _ in 1..1024 {
            table.add(Object::Session(SessionId(0))).unwrap();
        }
        assert_eq!(table.add(Object::Session(SessionId(0))), None);
        assert!(table.close(2).is_some());
        assert_eq!(table.add(Object::Session(SessionId(0))), Some(1025));
    }
}

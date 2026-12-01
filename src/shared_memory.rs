// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shared memory objects: memory that an HLE service fills and gives to
//! the process as a handle, which the process maps with
//! svcMapSharedMemory. For example pl:u gives the shared fonts this way.
//!
//! The process memory (`UserMemory`) holds the bytes of each object. A
//! service names its shared memory, and `SharedMemories` creates it at the
//! first request that gives it; later requests, also from other sessions,
//! give the same memory, as the services of Horizon have one shared memory
//! for all their sessions.

use std::collections::BTreeMap;

use crate::hv::Error;
use crate::kernel::UserMemory;
use crate::memory_map::Permission;

/// The memory of a shared memory object in the process memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SharedMemoryId(pub usize);

/// A shared memory object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedMemory {
    pub id: SharedMemoryId,
    /// The size in bytes: a multiple of the 4 KiB page size.
    pub size: u64,
    /// The permission that the process must map the memory with.
    pub permission: Permission,
}

/// The shared memory objects of the services, by name.
#[derive(Default)]
pub struct SharedMemories {
    named: BTreeMap<&'static str, SharedMemory>,
}

impl SharedMemories {
    /// The shared memory `name`, if a service created it.
    pub fn get(&self, name: &str) -> Option<SharedMemory> {
        self.named.get(name).copied()
    }

    /// The shared memory `name`. The first call creates it in `memory`:
    /// `size` bytes, with the bytes of `contents` at the start and zeros
    /// after them, which the process maps with `permission`.
    pub fn get_or_create(
        &mut self,
        memory: &dyn UserMemory,
        name: &'static str,
        size: u64,
        permission: Permission,
        contents: &dyn Fn() -> Vec<u8>,
    ) -> Result<SharedMemory, Error> {
        if let Some(&shared) = self.named.get(name) {
            return Ok(shared);
        }
        let bytes = contents();
        if bytes.len() as u64 > size {
            return Err(Error::Unsupported(format!(
                "{:#x} bytes of contents in the {size:#x}-byte shared memory {name}",
                bytes.len()
            )));
        }
        let id = memory.create_shared_memory(size)?;
        memory.write_shared_memory(id, 0, &bytes)?;
        let shared = SharedMemory {
            id,
            size,
            permission,
        };
        self.named.insert(name, shared);
        Ok(shared)
    }
}

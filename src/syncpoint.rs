// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The sync points of the GPU host: counters that the GPU increments when
//! it completes work, and that programs wait for. Smac has the 192 sync
//! points of Eden, with the IDs that Eden reserves (nvdrv/core/
//! syncpoint_manager.h and .cpp): 26 and 27 for the vertical blanks of the
//! displays, 0xC for VIC, 0x36 for NVDEC and 0x37 for NVJPG.

use std::sync::{Arc, Mutex, MutexGuard};

/// The number of sync points: Eden's SyncpointCount.
pub const SYNCPOINT_COUNT: usize = 192;

/// The sync points that Eden reserves when it starts.
const RESERVED: [usize; 5] = [26, 27, 0xc, 0x36, 0x37];

#[derive(Clone, Copy, Debug, Default)]
struct SyncPoint {
    reserved: bool,
    /// The value that the sync point reaches when the work that the
    /// programs gave completes.
    max: u32,
    /// The value of the sync point: the increments of the work that
    /// completed.
    value: u32,
}

/// The sync points, which all the GPU devices share.
#[derive(Clone)]
pub struct SyncPoints(Arc<Mutex<Vec<SyncPoint>>>);

impl Default for SyncPoints {
    fn default() -> SyncPoints {
        let mut points = vec![SyncPoint::default(); SYNCPOINT_COUNT];
        for id in RESERVED {
            points[id].reserved = true;
        }
        SyncPoints(Arc::new(Mutex::new(points)))
    }
}

impl SyncPoints {
    /// Reserves the first free sync point from 1, as Eden does
    /// (FindFreeSyncpoint), or `None` if all are reserved.
    pub fn allocate(&self) -> Option<u32> {
        let mut points = self.lock();
        let id = (1..SYNCPOINT_COUNT).find(|&id| !points[id].reserved)?;
        points[id].reserved = true;
        Some(id as u32)
    }

    /// Adds `amount` to the maximum of the sync point `id`, for new work of
    /// the GPU, and gives the new maximum (Eden IncrementSyncpointMaxExt).
    /// The value grows when the work completes (`complete`).
    pub fn submit(&self, id: u32, amount: u32) -> u32 {
        let mut points = self.lock();
        let point = &mut points[id as usize];
        point.max = point.max.wrapping_add(amount);
        point.max
    }

    /// Adds `amount` to the value of the sync point `id`, for work of the
    /// GPU that completed.
    pub fn complete(&self, id: u32, amount: u32) {
        if let Some(point) = self.lock().get_mut(id as usize) {
            point.value = point.value.wrapping_add(amount);
        }
    }

    /// True if the value of the sync point `id` reached `threshold`: the
    /// threshold is not in the work that waits, from the value to the
    /// maximum, with wrapping, as in Eden (nvdrv/core/syncpoint_manager.cpp,
    /// HasSyncpointExpired). A threshold that no work reaches counts as
    /// reached.
    pub fn reached(&self, id: u32, threshold: u32) -> bool {
        self.lock().get(id as usize).is_none_or(|point| {
            point.max.wrapping_sub(threshold) >= point.value.wrapping_sub(threshold)
        })
    }

    /// Frees the sync point `id`, as Eden does when a channel closes
    /// (FreeSyncpoint).
    pub fn free(&self, id: u32) {
        self.lock()[id as usize] = SyncPoint::default();
    }

    /// True if `allocate` gave the sync point `id`, and it is not free.
    pub fn is_allocated(&self, id: u32) -> bool {
        let index = id as usize;
        !RESERVED.contains(&index) && self.lock().get(index).is_some_and(|point| point.reserved)
    }

    /// A line for each sync point with work, for reports: its value and its
    /// maximum.
    pub fn report(&self) -> Vec<String> {
        self.lock()
            .iter()
            .enumerate()
            .filter(|(_, point)| point.max != 0 || point.value != 0)
            .map(|(id, point)| format!("sync point {id}: value {} of {}", point.value, point.max))
            .collect()
    }

    /// The value of the sync point `id`.
    pub fn value(&self, id: u32) -> u32 {
        self.lock()[id as usize].value
    }

    /// The fence of the sync point `id`: its ID and its maximum value (Eden
    /// GetSyncpointFence).
    pub fn fence(&self, id: u32) -> (u32, u32) {
        (id, self.lock()[id as usize].max)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<SyncPoint>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Allocation skips 0 and the reserved sync points.
    #[test]
    fn allocation_skips_the_reserved_sync_points() {
        let points = SyncPoints::default();
        let ids: Vec<u32> = std::iter::from_fn(|| points.allocate()).collect();
        assert_eq!(ids.len(), SYNCPOINT_COUNT - 1 - RESERVED.len());
        assert_eq!(ids[..3], [1, 2, 3]);
        assert!(!ids.contains(&0xc) && !ids.contains(&26) && !ids.contains(&0x37));
        assert_eq!(points.fence(5), (5, 0));
        assert_eq!(points.submit(5, 2), 2);
        assert_eq!(points.submit(5, 3), 5);
        assert_eq!(points.fence(5), (5, 5));
        // The value grows when the work completes.
        assert_eq!(points.value(5), 0);
        assert!(points.reached(5, 0));
        assert!(!points.reached(5, 2));
        points.complete(5, 2);
        assert_eq!(points.value(5), 2);
        assert!(points.reached(5, 2) && !points.reached(5, 3));
        // A threshold beyond the maximum counts as reached, as in Eden.
        assert!(points.reached(5, 9));
    }

    /// The report names the sync points with work.
    #[test]
    fn the_report_names_the_sync_points_with_work() {
        let points = SyncPoints::default();
        points.submit(5, 2);
        points.complete(5, 1);
        assert_eq!(points.report(), ["sync point 5: value 1 of 2"]);
    }

    #[test]
    fn a_free_sync_point_is_allocated_again() {
        let points = SyncPoints::default();
        assert_eq!(points.allocate(), Some(1));
        assert_eq!(points.allocate(), Some(2));
        points.submit(1, 4);
        assert!(points.is_allocated(1));
        assert!(!points.is_allocated(26) && !points.is_allocated(3));
        points.free(1);
        assert!(!points.is_allocated(1));
        assert_eq!(points.allocate(), Some(1));
        assert_eq!(points.fence(1), (1, 0));
    }
}

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest thread scheduler: which thread each core runs.
//!
//! A thread has a priority from 0 to 0x3f, and a lower value is a higher
//! priority (Switchbrew SVC page, SetThreadPriority). Each thread runs on
//! one core. A core runs the runnable thread of the highest priority on
//! it, and threads of one priority run in the order in which they became
//! runnable. A thread that a thread of a higher priority preempts keeps its
//! place, as in yuzu: a running thread is runnable there, and its priority
//! queue changes only when a thread stops or starts being runnable
//! (KScheduler::OnThreadStateChanged). A yield puts a running thread behind
//! the others of its priority.
//!
//! Horizon also moves the first thread of priority 59 (63 on core 3) to
//! the back of its queue every 10 ms (yuzu GlobalSchedulerContext::
//! PreemptThreads and KScheduler::RotateScheduledQueue). Smac does not.
//!
//! A core with no runnable thread of its own takes the best runnable
//! thread of a busy core whose affinity mask has the core, as Horizon
//! migrates suggested threads to idle cores (Eden k_scheduler.cpp,
//! UpdateHighestPriorityThreadsImpl).

use std::collections::BTreeMap;

/// The number of guest cores: the cores that Switch 2 applications use
/// (NUM_CPU_CORES in Lichii and Eglantine, src/core/hardware_properties.h).
pub const CORE_COUNT: usize = 6;

/// The lowest priority, 0x3f.
pub const LOWEST_PRIORITY: u8 = 0x3f;

/// A thread of the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadId(pub u64);

/// What a thread does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Created and not started.
    Created,
    /// Ready to run, in the queue of its core.
    Runnable,
    /// On its core.
    Running,
    /// Waiting for an event or a time.
    Waiting,
    Exited,
}

#[derive(Clone, Copy, Debug)]
struct Thread {
    priority: u8,
    core: usize,
    /// The cores that the thread may run on: bit `n` for core `n`.
    affinity: u64,
    /// The ideal core that svcSetThreadCoreMask gave last, which can be -1
    /// (IdealCoreDontCare), as Eden keeps it (KThread::SetCoreMask,
    /// m_virtual_ideal_core_id).
    ideal: i32,
    state: State,
    /// The order in which runnable threads of one priority run.
    queued: u64,
}

/// The threads of a process and their cores.
#[derive(Clone, Debug, Default)]
pub struct Scheduler {
    threads: BTreeMap<ThreadId, Thread>,
    running: [Option<ThreadId>; CORE_COUNT],
    next_queued: u64,
}

impl Scheduler {
    /// Adds a thread that is not started. Panics if `priority` is above
    /// `LOWEST_PRIORITY`, `core` is not a core, or the thread exists: the
    /// kernel checks these first.
    pub fn add(&mut self, id: ThreadId, priority: u8, core: usize) {
        assert!(priority <= LOWEST_PRIORITY && core < CORE_COUNT);
        let thread = Thread {
            priority,
            core,
            affinity: 1 << core,
            ideal: core as i32,
            state: State::Created,
            queued: 0,
        };
        assert!(self.threads.insert(id, thread).is_none(), "{id:?} exists");
    }

    pub fn state(&self, id: ThreadId) -> Option<State> {
        self.threads.get(&id).map(|thread| thread.state)
    }

    /// Gives a thread `priority`. A runnable thread goes behind the other
    /// runnable threads of its new priority, as in Eden
    /// (KPriorityQueue::ChangePriority). The same priority changes
    /// nothing (Eden KThread::RestorePriority).
    pub fn set_priority(&mut self, id: ThreadId, priority: u8) {
        assert!(priority <= LOWEST_PRIORITY);
        if self.threads[&id].priority == priority {
            return;
        }
        let queued = self.take_queue_position();
        let thread = self.threads.get_mut(&id).expect("a thread of the process");
        thread.priority = priority;
        if thread.state == State::Runnable {
            thread.queued = queued;
        }
    }

    pub fn priority(&self, id: ThreadId) -> Option<u8> {
        self.threads.get(&id).map(|thread| thread.priority)
    }

    /// Makes `core` the core of a thread, and gives its old core. A thread
    /// that moves goes behind the other threads of its priority on its new
    /// core, as in Eden (KPriorityQueue::ChangeAffinityMask). A running
    /// thread keeps running on its old core until `preempt`.
    pub fn set_core(&mut self, id: ThreadId, core: usize) -> usize {
        assert!(core < CORE_COUNT);
        let queued = self.take_queue_position();
        let thread = self.threads.get_mut(&id).expect("a thread of the process");
        if thread.core != core {
            thread.queued = queued;
        }
        std::mem::replace(&mut thread.core, core)
    }

    /// The core that runs thread `id`, if one does.
    /// Sets the ideal core of thread `id` and the cores that it may run
    /// on: bit `n` for core `n` (svcSetThreadCoreMask).
    pub fn set_affinity(&mut self, id: ThreadId, ideal: i32, mask: u64) {
        let thread = self.threads.get_mut(&id).expect("a thread of the process");
        thread.ideal = ideal;
        thread.affinity = mask;
    }

    /// The ideal core and the affinity mask of thread `id`
    /// (svcGetThreadCoreMask).
    pub fn core_mask(&self, id: ThreadId) -> Option<(i32, u64)> {
        self.threads
            .get(&id)
            .map(|thread| (thread.ideal, thread.affinity))
    }

    pub fn running_core(&self, id: ThreadId) -> Option<usize> {
        self.running.iter().position(|&running| running == Some(id))
    }

    pub fn core(&self, id: ThreadId) -> Option<usize> {
        self.threads.get(&id).map(|thread| thread.core)
    }

    /// The thread that `core` runs.
    pub fn running(&self, core: usize) -> Option<ThreadId> {
        self.running[core]
    }

    /// Makes a thread that is created or waiting runnable. Gives its core
    /// if the core must stop its running thread for it: the new thread
    /// has a higher priority.
    pub fn make_runnable(&mut self, id: ThreadId) -> Option<usize> {
        let queued = self.take_queue_position();
        let thread = self.threads.get_mut(&id).expect("a thread of the process");
        assert!(
            matches!(thread.state, State::Created | State::Waiting),
            "{id:?} is {:?}",
            thread.state
        );
        thread.state = State::Runnable;
        thread.queued = queued;
        let core = thread.core;
        self.should_preempt(core).then_some(core)
    }

    /// True if the thread that `core` runs moved to another core, or if a
    /// runnable thread of `core` has a higher priority than it.
    pub fn should_preempt(&self, core: usize) -> bool {
        let Some(running) = self.running[core] else {
            return false;
        };
        let running = &self.threads[&running];
        running.core != core
            || self
                .best(core)
                .is_some_and(|best| self.threads[&best].priority < running.priority)
    }

    /// Starts the runnable thread of `core` with the highest priority, and
    /// gives it. The core must run no thread.
    pub fn take_next(&mut self, core: usize) -> Option<ThreadId> {
        assert!(self.running[core].is_none(), "core {core} runs a thread");
        let id = self.best(core).or_else(|| self.migrate(core))?;
        self.threads.get_mut(&id).unwrap().state = State::Running;
        self.running[core] = Some(id);
        Some(id)
    }

    /// Takes the running thread off `core`, and gives it the state `state`:
    /// runnable (it goes behind the other runnable threads of its
    /// priority), waiting or exited. Gives the thread.
    pub fn stop_running(&mut self, core: usize, state: State) -> ThreadId {
        assert!(matches!(
            state,
            State::Runnable | State::Waiting | State::Exited
        ));
        let id = self.running[core].take().expect("the core runs a thread");
        let queued = self.take_queue_position();
        let thread = self.threads.get_mut(&id).unwrap();
        thread.state = state;
        thread.queued = queued;
        id
    }

    /// Removes a thread that exited or never started.
    pub fn remove(&mut self, id: ThreadId) {
        let thread = self.threads.remove(&id).expect("a thread of the process");
        assert!(
            matches!(thread.state, State::Created | State::Exited),
            "{id:?} is {:?}",
            thread.state
        );
    }

    /// True if a started thread did not exit: it is runnable, running or
    /// waiting.
    pub fn has_live_threads(&self) -> bool {
        self.threads.values().any(|thread| {
            matches!(
                thread.state,
                State::Runnable | State::Running | State::Waiting
            )
        })
    }

    /// Takes the running thread off `core` for a thread of a higher
    /// priority. It stays runnable, before the other runnable threads of
    /// its priority. Gives the thread.
    pub fn preempt(&mut self, core: usize) -> ThreadId {
        let id = self.running[core].take().expect("the core runs a thread");
        self.threads.get_mut(&id).unwrap().state = State::Runnable;
        id
    }

    /// The runnable thread of `core` with the highest priority, then the
    /// longest in the queue.
    fn best(&self, core: usize) -> Option<ThreadId> {
        self.threads
            .iter()
            .filter(|(_, thread)| thread.core == core && thread.state == State::Runnable)
            .min_by_key(|(_, thread)| (thread.priority, thread.queued))
            .map(|(&id, _)| id)
    }

    /// Moves to `core` the best runnable thread of another core that runs
    /// a thread, if its affinity has `core`, and gives it.
    fn migrate(&mut self, core: usize) -> Option<ThreadId> {
        let id = self
            .threads
            .iter()
            .filter(|(_, thread)| {
                thread.state == State::Runnable
                    && thread.core != core
                    && thread.affinity & 1 << core != 0
                    && self.running[thread.core].is_some()
            })
            .min_by_key(|(_, thread)| (thread.priority, thread.queued))
            .map(|(&id, _)| id)?;
        self.threads.get_mut(&id).unwrap().core = core;
        Some(id)
    }

    fn take_queue_position(&mut self) -> u64 {
        self.next_queued += 1;
        self.next_queued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An idle core takes a runnable thread of a busy core whose affinity
    /// has it; a thread without that core in its affinity stays.
    #[test]
    fn an_idle_core_takes_a_waiting_thread_of_its_affinity() {
        let mut scheduler = Scheduler::default();
        for id in 1..=3 {
            scheduler.add(ThreadId(id), 44, 0);
            scheduler.make_runnable(ThreadId(id));
        }
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
        assert_eq!(scheduler.take_next(1), None);
        scheduler.set_affinity(ThreadId(3), 0, 0b11);
        assert_eq!(scheduler.take_next(1), Some(ThreadId(3)));
        assert_eq!(scheduler.core(ThreadId(3)), Some(1));
        assert_eq!(scheduler.core(ThreadId(2)), Some(0));
    }

    /// A scheduler with runnable threads, each given as (ID, priority,
    /// core).
    fn started(threads: &[(u64, u8, usize)]) -> Scheduler {
        let mut scheduler = Scheduler::default();
        for &(id, priority, core) in threads {
            scheduler.add(ThreadId(id), priority, core);
            scheduler.make_runnable(ThreadId(id));
        }
        scheduler
    }

    /// A runnable thread that moves runs on its new core. A running thread
    /// that moves makes its old core stop it, then runs on the new core.
    #[test]
    fn a_thread_that_moves_runs_on_its_new_core() {
        let mut scheduler = started(&[(1, 0x2c, 0), (2, 0x30, 0)]);
        assert_eq!(scheduler.set_core(ThreadId(2), 1), 0);
        assert_eq!(scheduler.take_next(1), Some(ThreadId(2)));
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
        assert!(!scheduler.should_preempt(0));
        scheduler.set_core(ThreadId(1), 2);
        assert_eq!(scheduler.running_core(ThreadId(1)), Some(0));
        assert!(scheduler.should_preempt(0));
        assert_eq!(scheduler.preempt(0), ThreadId(1));
        assert_eq!(scheduler.running_core(ThreadId(1)), None);
        assert_eq!(scheduler.take_next(0), None);
        assert_eq!(scheduler.take_next(2), Some(ThreadId(1)));
    }

    /// A thread that moves goes behind the threads of its priority that
    /// wait on its new core.
    #[test]
    fn a_thread_that_moves_goes_behind_the_threads_of_its_new_core() {
        let mut scheduler = started(&[(3, 0x2c, 0), (4, 0x2c, 2)]);
        scheduler.set_core(ThreadId(3), 2);
        assert_eq!(scheduler.take_next(2), Some(ThreadId(4)));
    }

    /// A runnable thread that gets a higher priority than the running
    /// thread of its core preempts it, behind the threads of its new
    /// priority.
    #[test]
    fn a_new_priority_can_preempt() {
        let mut scheduler = started(&[(1, 0x2c, 0), (2, 0x30, 0), (3, 0x20, 0)]);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(3)));
        scheduler.stop_running(0, State::Waiting);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
        assert!(!scheduler.should_preempt(0));
        scheduler.set_priority(ThreadId(2), 0x2b);
        assert!(scheduler.should_preempt(0));
        assert_eq!(scheduler.priority(ThreadId(2)), Some(0x2b));
    }

    /// The same priority keeps the place of a runnable thread.
    #[test]
    fn the_same_priority_keeps_the_queue() {
        let mut scheduler = started(&[(1, 0x2c, 0), (2, 0x2c, 0)]);
        scheduler.set_priority(ThreadId(1), 0x2c);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
    }

    #[test]
    fn a_core_runs_its_thread_of_the_highest_priority() {
        let mut scheduler = started(&[(1, 44, 0), (2, 30, 0), (3, 10, 1)]);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(2)));
        assert_eq!(scheduler.take_next(1), Some(ThreadId(3)));
        assert_eq!(scheduler.take_next(2), None);
        assert_eq!(scheduler.state(ThreadId(2)), Some(State::Running));
        assert_eq!(scheduler.state(ThreadId(1)), Some(State::Runnable));
    }

    #[test]
    fn threads_of_one_priority_run_in_order_and_a_yield_goes_last() {
        let mut scheduler = started(&[(1, 44, 0), (2, 44, 0), (3, 44, 0)]);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
        assert_eq!(scheduler.stop_running(0, State::Runnable), ThreadId(1));
        assert_eq!(scheduler.take_next(0), Some(ThreadId(2)));
        scheduler.stop_running(0, State::Runnable);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(3)));
        scheduler.stop_running(0, State::Runnable);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
    }

    #[test]
    fn a_waiting_thread_does_not_run_until_it_is_runnable() {
        let mut scheduler = started(&[(1, 44, 0)]);
        scheduler.take_next(0);
        scheduler.stop_running(0, State::Waiting);
        assert_eq!(scheduler.take_next(0), None);
        assert_eq!(scheduler.make_runnable(ThreadId(1)), None);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
    }

    #[test]
    fn a_new_thread_of_a_higher_priority_preempts_its_core() {
        let mut scheduler = started(&[(1, 44, 0), (2, 44, 1)]);
        scheduler.take_next(0);
        scheduler.take_next(1);
        scheduler.add(ThreadId(3), /* priority= */ 20, /* core= */ 0);
        assert_eq!(scheduler.make_runnable(ThreadId(3)), Some(0));
        assert!(scheduler.should_preempt(0));
        // The same priority or a lower one does not preempt.
        scheduler.add(ThreadId(4), /* priority= */ 44, /* core= */ 1);
        assert_eq!(scheduler.make_runnable(ThreadId(4)), None);
        scheduler.add(ThreadId(5), /* priority= */ 50, /* core= */ 1);
        assert_eq!(scheduler.make_runnable(ThreadId(5)), None);
        // A core with no thread runs the new one when it asks.
        scheduler.stop_running(0, State::Runnable);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(3)));
    }

    #[test]
    fn a_preempted_thread_runs_before_the_others_of_its_priority() {
        let mut scheduler = started(&[(1, 44, 0), (2, 44, 0)]);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
        scheduler.add(ThreadId(3), /* priority= */ 20, /* core= */ 0);
        scheduler.make_runnable(ThreadId(3));
        assert_eq!(scheduler.preempt(0), ThreadId(1));
        assert_eq!(scheduler.state(ThreadId(1)), Some(State::Runnable));
        assert_eq!(scheduler.take_next(0), Some(ThreadId(3)));
        scheduler.stop_running(0, State::Exited);
        assert_eq!(scheduler.take_next(0), Some(ThreadId(1)));
    }

    #[test]
    fn an_exited_thread_never_runs_again() {
        let mut scheduler = started(&[(1, 44, 0)]);
        scheduler.take_next(0);
        scheduler.stop_running(0, State::Exited);
        assert_eq!(scheduler.state(ThreadId(1)), Some(State::Exited));
        assert_eq!(scheduler.take_next(0), None);
    }

    #[test]
    fn a_removed_thread_is_gone() {
        let mut scheduler = started(&[(1, 44, 0), (2, 44, 0)]);
        scheduler.add(ThreadId(3), /* priority= */ 44, /* core= */ 0);
        scheduler.take_next(0);
        assert!(scheduler.has_live_threads());
        scheduler.stop_running(0, State::Exited);
        scheduler.remove(ThreadId(1));
        assert_eq!(scheduler.state(ThreadId(1)), None);
        assert!(scheduler.has_live_threads());
        scheduler.take_next(0);
        scheduler.stop_running(0, State::Exited);
        // Thread 3 never started.
        assert!(!scheduler.has_live_threads());
        scheduler.remove(ThreadId(3));
        assert_eq!(scheduler.state(ThreadId(3)), None);
    }

    #[test]
    #[should_panic(expected = "is Running")]
    fn a_running_thread_cannot_become_runnable_again() {
        let mut scheduler = started(&[(1, 44, 0)]);
        scheduler.take_next(0);
        scheduler.make_runnable(ThreadId(1));
    }
}

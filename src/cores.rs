// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest cores: a host thread with a vCPU for each core. The cores
//! share the kernel, and its scheduler gives each core its threads.
//!
//! A core runs a thread until an SVC switches threads. Then it runs the
//! next thread of the core, or waits until a thread becomes runnable or a
//! sleeping thread wakes. The run ends when the process exits, when a
//! core has an error, when a host thread of the run panics, or at the time
//! limit. Then each core stops its vCPU.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::hv::{Canceler, Control, Error, HostCallHandler, Vcpu, run_until_stop};
use crate::kernel::{Kernel, Next, UserMemory};
use crate::process::{Process, TLB_FLUSH_RETURN};
use crate::scheduler::CORE_COUNT;
use crate::syndrome::SystemRegisterAccess;

/// What the cores share.
struct Shared<M> {
    kernel: Mutex<Kernel<M>>,
    /// Signals a change that can end a wait: a thread became runnable, or
    /// the run ended.
    changed: Condvar,
    /// The cancelers of the vCPUs that run. A core removes its canceler
    /// before its vCPU is destroyed.
    cancelers: Mutex<[Option<Canceler>; CORE_COUNT]>,
}

/// Runs `process` on `CORE_COUNT` cores with `kernel`, until the process
/// exits, a core has an error, or `limit` passes. Gives back the kernel,
/// and how the run ended.
pub fn run<M: UserMemory + Send>(
    process: &Process<'_>,
    mut kernel: Kernel<M>,
    limit: Option<Duration>,
) -> (Kernel<M>, Result<(), Error>) {
    kernel.prepare_main_thread(process.main_context());
    let shared = Shared {
        kernel: Mutex::new(kernel),
        changed: Condvar::new(),
        cancelers: Mutex::new(Default::default()),
    };
    thread::scope(|scope| {
        for core in 0..CORE_COUNT {
            let shared = &shared;
            scope.spawn(move || {
                if let Err(error) = catch_panic(|| run_core(shared, process, core)) {
                    end(shared, Err(error));
                }
            });
        }
        let timer = catch_panic(|| {
            wait_for_the_end(&shared, limit);
            Ok(())
        });
        if let Err(error) = timer {
            end(&shared, Err(error));
        }
    });
    // After a panic, the kernel gives only how the run ended and its
    // records.
    let mut kernel = shared
        .kernel
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let result = kernel.take_outcome().unwrap_or(Ok(()));
    (kernel, result)
}

/// Waits until the run ends, and ends it at `limit`.
fn wait_for_the_end<M: UserMemory>(shared: &Shared<M>, limit: Option<Duration>) {
    let deadline = limit.map(|limit| Instant::now() + limit);
    let mut kernel = lock(&shared.kernel);
    while kernel.outcome().is_none() {
        kernel = match deadline {
            None => shared.changed.wait(kernel).expect("a core panicked"),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    drop(kernel);
                    end(shared, Err(Error::TimeLimit(limit.unwrap())));
                    return;
                }
                let (kernel, _) = shared
                    .changed
                    .wait_timeout(kernel, deadline - now)
                    .expect("a core panicked");
                kernel
            }
        };
    }
}

/// Runs `f` on a host thread of the run, and gives a panic of `f` as
/// `Error::Panicked`. The thread then ends the run, so a panic does not
/// leave the other cores to run or wait for ever.
fn catch_panic(f: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
    // After a panic, the run only ends: `end` and `run` accept a poisoned
    // kernel, and nothing else uses the state that the panic left.
    panic::catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|payload| Err(Error::Panicked(panic_message(payload.as_ref()))))
}

/// The message of a panic.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        message.to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "a panic with no message".to_string()
    }
}

/// Ends the run with `result`, unless it ended, and stops each core. It
/// accepts a kernel that a panic poisoned.
fn end<M: UserMemory>(shared: &Shared<M>, result: Result<(), Error>) {
    lock_poisoned(&shared.kernel).end(result);
    shared.changed.notify_all();
    for canceler in lock_poisoned(&shared.cancelers).iter().flatten() {
        // A canceler of a vCPU that exists can fail only if
        // Hypervisor.framework fails, and the run ends anyway.
        let _ = canceler.cancel();
    }
}

/// The host thread of `core`.
fn run_core<M: UserMemory + Send>(
    shared: &Shared<M>,
    process: &Process<'_>,
    core: usize,
) -> Result<(), Error> {
    let mut vcpu = process.core_vcpu()?;
    // Dropped before the vCPU, also in a panic.
    let _registration = Registration::new(&shared.cancelers, core, vcpu.canceler());
    let mut handler = CoreHandler { shared, core };
    match handler.enter_next(&mut vcpu) {
        Ok(Control::Continue) => run_until_stop(&mut vcpu, &mut handler),
        Ok(Control::Stop) => Ok(()),
        Err(error) => Err(error),
    }
}

/// The canceler of the vCPU of a core in the cancelers of the run, until
/// the drop.
struct Registration<'a> {
    cancelers: &'a Mutex<[Option<Canceler>; CORE_COUNT]>,
    core: usize,
}

impl Registration<'_> {
    fn new(
        cancelers: &Mutex<[Option<Canceler>; CORE_COUNT]>,
        core: usize,
        canceler: Canceler,
    ) -> Registration<'_> {
        lock(cancelers)[core] = Some(canceler);
        Registration { cancelers, core }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        lock_poisoned(self.cancelers)[self.core] = None;
    }
}

/// The handler of one core.
struct CoreHandler<'a, M> {
    shared: &'a Shared<M>,
    core: usize,
}

impl<M: UserMemory> CoreHandler<'_, M> {
    /// Waits for the next thread of the core and enters it. `Stop` if the
    /// run ended first.
    fn enter_next(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let mut kernel = lock(&self.shared.kernel);
        loop {
            if kernel.outcome().is_some() {
                return Ok(Control::Stop);
            }
            let now = Instant::now();
            kernel.wake_sleepers(now);
            self.preempt(&mut kernel);
            if kernel.enter_next(self.core, vcpu, TLB_FLUSH_RETURN)? {
                return Ok(Control::Continue);
            }
            kernel = match kernel.next_deadline() {
                None => self.shared.changed.wait(kernel).expect("a core panicked"),
                Some(deadline) => {
                    let timeout = deadline.saturating_duration_since(now);
                    let (kernel, _) = self
                        .shared
                        .changed
                        .wait_timeout(kernel, timeout)
                        .expect("a core panicked");
                    kernel
                }
            };
        }
    }

    /// Signals the waiting cores, and stops the vCPUs of the other cores
    /// that must stop their thread.
    fn preempt(&self, kernel: &mut MutexGuard<'_, Kernel<M>>) {
        let cores = kernel.take_preempt();
        self.shared.changed.notify_all();
        let cancelers = lock(&self.shared.cancelers);
        for core in cores.into_iter().filter(|&core| core != self.core) {
            if let Some(canceler) = &cancelers[core] {
                let _ = canceler.cancel();
            }
        }
    }
}

impl<M: UserMemory> HostCallHandler for CoreHandler<'_, M> {
    fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
        Err(Error::UnimplementedHostCall { immediate })
    }

    fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
        let mut kernel = lock(&self.shared.kernel);
        let next = kernel.dispatch(vcpu, number, self.core)?;
        self.preempt(&mut kernel);
        drop(kernel);
        match next {
            Next::Continue => Ok(Control::Continue),
            Next::Switch => self.enter_next(vcpu),
            Next::Stop => {
                end(self.shared, Ok(()));
                Ok(Control::Stop)
            }
        }
    }

    fn system_register_trap(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        access: SystemRegisterAccess,
    ) -> Result<Option<Control>, Error> {
        lock(&self.shared.kernel).system_register_trap(vcpu, access)
    }

    /// The run ended: `end` stopped the vCPU.
    fn canceled(&mut self, _vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        if lock(&self.shared.kernel).outcome().is_some() {
            return Ok(Control::Stop);
        }
        // Another stop, from a preemption request: the thread continues.
        Ok(Control::Continue)
    }
}

/// Locks `mutex`. A panic of another core with the lock is a panic here
/// too.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("a core panicked")
}

/// Locks `mutex`, also after a panic of another thread with the lock.
fn lock_poisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

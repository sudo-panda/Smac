// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest cores: a host thread with a vCPU for each core. The cores
//! share the kernel, and its scheduler gives each core its threads.
//!
//! A core runs a thread until an SVC switches threads, until a thread of a
//! higher priority preempts it, or until the thread moves to another core
//! (svcSetThreadCoreMask). Then it runs the next thread of the
//! core, or waits until a thread becomes runnable. The host thread of the
//! run is the timer: it wakes the waiting threads at their deadlines. The
//! run ends when the process exits, when a core has an error, when a host
//! thread of the run panics, or at the time limit. Then each core stops its
//! vCPU. The timer also runs the periodic tasks of the kernel.
//!
//! A preemption stops the vCPU of a core with `Canceler::cancel`. The core
//! takes the thread off when the vCPU is at a place where the kernel knows
//! the state of the thread (`preemption_context`). Elsewhere, at the `hvc`
//! of a vector entry, the thread continues to the exit of the exception,
//! and the core checks again after it handles the exception: an SVC or a
//! counter read.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::context::ThreadContext;
use crate::hv::{Canceler, Control, Error, HostCallHandler, Reg, Vcpu, run_until_stop};
use crate::kernel::{Kernel, Next, UserMemory};
use crate::process::{EXCEPTION_RETURN, Process, TLB_FLUSH_CODE, TLB_FLUSH_RETURN};
use crate::scheduler::CORE_COUNT;
use crate::syndrome::SystemRegisterAccess;

/// The bits of CPSR that give the exception level and stack pointer: M[4:0].
const MODE_MASK: u64 = 0x1f;

/// M[4:0] for EL0 in AArch64 (EL0t).
const MODE_EL0T: u64 = 0;

/// What the cores share.
struct Shared<M> {
    kernel: Mutex<Kernel<M>>,
    /// Signals a change that can end a wait: a thread became runnable or
    /// got a deadline, or the run ended.
    changed: Condvar,
    /// The cancelers of the vCPUs that run. A core removes its canceler
    /// before its vCPU is destroyed.
    cancelers: Mutex<[Option<Canceler>; CORE_COUNT]>,
}

/// Runs `process` on `CORE_COUNT` cores with `kernel`, until the process
/// exits, a core has an error, a host thread of the run panics, or `limit`
/// passes. Gives back the kernel, and how the run ended.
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
            let spawned = thread::Builder::new()
                .name(format!("core {core}"))
                .spawn_scoped(scope, move || {
                    if let Err(error) = catch_panic(|| run_core(shared, process, core)) {
                        end(shared, Err(error));
                    }
                });
            // The cores that started stop, and the timer returns at once.
            if let Err(error) = spawned {
                let reason = error.to_string();
                end(shared, Err(Error::HostThread { core, reason }));
                break;
            }
        }
        let timer = catch_panic(|| {
            keep_time(&shared, limit);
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

/// The timer of the run: wakes the waiting threads at their deadlines, runs
/// the periodic tasks when they are due, and ends the run at `limit`.
/// Returns when the run ends.
fn keep_time<M: UserMemory>(shared: &Shared<M>, limit: Option<Duration>) {
    let end_at = limit.map(|limit| Instant::now() + limit);
    let mut kernel = lock(&shared.kernel);
    while kernel.outcome().is_none() {
        let now = Instant::now();
        if let (Some(limit), Some(end_at)) = (limit, end_at)
            && now >= end_at
        {
            drop(kernel);
            end(shared, Err(Error::TimeLimit(limit)));
            return;
        }
        kernel.wake_due(now);
        if let Err(error) = kernel.run_due_tasks(now) {
            drop(kernel);
            end(shared, Err(error));
            return;
        }
        signal(shared, &mut kernel, None);
        let next = end_at
            .into_iter()
            .chain(kernel.next_deadline())
            .chain(kernel.next_task())
            .min();
        kernel = match next {
            None => wait(&shared.changed, kernel),
            Some(next) => {
                wait_timeout(&shared.changed, kernel, next.saturating_duration_since(now))
            }
        };
    }
}

/// Wakes the waiting cores and the timer after a change, and stops the
/// vCPUs of the cores that must stop their thread, other than `current`.
fn signal<M: UserMemory>(shared: &Shared<M>, kernel: &mut Kernel<M>, current: Option<usize>) {
    if kernel.take_wakeup() {
        shared.changed.notify_all();
    }
    let cores = kernel.take_preempt();
    if cores.is_empty() {
        return;
    }
    let cancelers = lock(&shared.cancelers);
    for core in cores.into_iter().filter(|&core| Some(core) != current) {
        if let Some(canceler) = &cancelers[core] {
            // A canceler of a vCPU that exists can fail only if
            // Hypervisor.framework fails, and the core then runs its
            // thread until its next exit.
            let _ = canceler.cancel();
        }
    }
}

/// Runs `f` on a host thread of the run, and gives a panic of `f` as
/// `Error::Panicked`. The thread then ends the run, so a panic does not
/// leave the other cores to run or wait for ever. A thread that stops
/// because another thread panicked with a lock (`Poisoned`) gives no
/// error: the thread that panicked ends the run with its own message.
fn catch_panic(f: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
    // After a panic, the run only ends: `end` and `run` accept a poisoned
    // kernel, and nothing else uses the state that the panic left.
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) if payload.is::<Poisoned>() => Ok(()),
        Err(payload) => Err(Error::Panicked(panic_message(payload.as_ref()))),
    }
}

/// The unwind of a host thread of the run that found a lock poisoned:
/// another thread panicked with it.
struct Poisoned;

/// Stops this host thread of the run, because another thread panicked
/// with a lock. `resume_unwind` does not run the panic hook: this is not a
/// new panic.
fn stop_poisoned() -> ! {
    panic::resume_unwind(Box::new(Poisoned))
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

/// The context of the thread that `vcpu` runs, if the core can take the
/// thread off here:
///
/// - At EL0, PC and CPSR hold the state of the thread.
/// - At EL1, at the `eret` after the host handled an exception from EL0,
///   or in the TLB flush code that enters a thread, ELR_EL1 and SPSR_EL1
///   hold it.
///
/// `None` at other EL1 addresses, such as the `hvc` of a vector entry
/// before the host handled the exception: there the thread must continue.
pub fn preemption_context(vcpu: &Vcpu<'_>) -> Result<Option<ThreadContext>, Error> {
    if vcpu.reg(Reg::CPSR)? & MODE_MASK == MODE_EL0T {
        return ThreadContext::save_at_el0(vcpu).map(Some);
    }
    let pc = vcpu.reg(Reg::PC)?;
    if pc == EXCEPTION_RETURN || TLB_FLUSH_CODE.contains(&pc) {
        return ThreadContext::save(vcpu).map(Some);
    }
    Ok(None)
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
            if kernel.enter_next(self.core, vcpu, TLB_FLUSH_RETURN)? {
                return Ok(Control::Continue);
            }
            kernel = wait(&self.shared.changed, kernel);
        }
    }

    /// If the thread of the core must stop (`Kernel::should_preempt`), and
    /// the core can take the thread off here, enters the next thread and
    /// wakes the cores that the change concerns. Otherwise the thread
    /// continues.
    fn switch_if_preempted(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let mut kernel = lock(&self.shared.kernel);
        if !kernel.should_preempt(self.core) {
            return Ok(Control::Continue);
        }
        let Some(context) = preemption_context(vcpu)? else {
            return Ok(Control::Continue);
        };
        kernel.preempt(self.core, context);
        signal(self.shared, &mut kernel, Some(self.core));
        drop(kernel);
        self.enter_next(vcpu)
    }
}

impl<M: UserMemory> HostCallHandler for CoreHandler<'_, M> {
    fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
        Err(Error::UnimplementedHostCall { immediate })
    }

    fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
        let mut kernel = lock(&self.shared.kernel);
        let next = kernel.dispatch(vcpu, number, self.core)?;
        signal(self.shared, &mut kernel, Some(self.core));
        drop(kernel);
        match next {
            Next::Continue => self.switch_if_preempted(vcpu),
            Next::Switch => self.enter_next(vcpu),
            Next::Stop => {
                end(self.shared, Ok(()));
                Ok(Control::Stop)
            }
        }
    }

    fn exception_places(&mut self, vcpu: &Vcpu<'_>) -> Result<Vec<String>, Error> {
        lock(&self.shared.kernel).exception_site(vcpu)
    }

    fn system_register_trap(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        access: SystemRegisterAccess,
    ) -> Result<Option<Control>, Error> {
        let control = lock(&self.shared.kernel).system_register_trap(vcpu, access)?;
        match control {
            Some(Control::Continue) => self.switch_if_preempted(vcpu).map(Some),
            control => Ok(control),
        }
    }

    /// A stop of the vCPU: the run ended, or a thread of a higher priority
    /// must preempt the thread of the core.
    fn canceled(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let mut kernel = lock(&self.shared.kernel);
        if kernel.outcome().is_some() {
            // The thread report shows where the running thread was.
            if let Some(context) = preemption_context(vcpu)? {
                kernel.note_running_context(self.core, context);
            }
            return Ok(Control::Stop);
        }
        drop(kernel);
        self.switch_if_preempted(vcpu)
    }
}

/// Locks `mutex`. After a panic of another thread with the lock, stops
/// this thread (`stop_poisoned`).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|_| stop_poisoned())
}

/// Waits on `condvar` with `guard`, as `lock` does after a panic.
fn wait<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar.wait(guard).unwrap_or_else(|_| stop_poisoned())
}

/// Waits on `condvar` with `guard` for at most `timeout`, as `lock` does
/// after a panic.
fn wait_timeout<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    timeout: Duration,
) -> MutexGuard<'a, T> {
    match condvar.wait_timeout(guard, timeout) {
        Ok((guard, _)) => guard,
        Err(_) => stop_poisoned(),
    }
}

/// Locks `mutex`, also after a panic of another thread with the lock.
fn lock_poisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_gives_its_message() {
        let result = catch_panic(|| panic!("a test panic"));
        assert_eq!(result, Err(Error::Panicked("a test panic".into())));
    }

    /// A thread that finds a lock poisoned stops without an error, so the
    /// thread that panicked gives the error of the run.
    #[test]
    fn a_thread_that_finds_a_lock_poisoned_stops_without_an_error() {
        let mutex = Mutex::new(());
        let _ = panic::catch_unwind(|| {
            let _guard = mutex.lock().unwrap();
            panic!("a test panic with the lock");
        });
        assert!(mutex.is_poisoned());
        let result = catch_panic(|| {
            let _guard = lock(&mutex);
            Ok(())
        });
        assert_eq!(result, Ok(()));
    }
}

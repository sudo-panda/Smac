// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The HLE kernel: Rust code that replaces the Horizon kernel calls (SVCs)
//! of one process.
//!
//! The SVC numbers and calling conventions come from the libnx source:
//! nx/source/kernel/svc.s and nx/include/switch/kernel/svc.h.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::time::{Duration, Instant};

use crate::clock::Clock;
use crate::compositor::{self, Screen};
use crate::context::ThreadContext;
use crate::event::{EventId, Events};
use crate::handle_table::{HandleTable, Object};
use crate::hid;
use crate::hv::{Control, Error, HostCallHandler, Reg, SysReg, Vcpu};
use crate::ipc::MESSAGE_SIZE;
use crate::layout::{ALIAS_REGION, ASLR_REGION, HEAP_REGION, REMOTE_REGION, STACK_REGION};
use crate::loader::{
    MAIN_THREAD_TLS, ProcessSettings, SVC_RETURN_TO_LOADER, THREAD_LOCAL_AREA, TLS_SIZE,
    TLS_THREAD_HANDLE_OFFSET,
};
use crate::memory_map::{
    MemoryInfo, Permission, RESULT_INVALID_ADDRESS, RESULT_INVALID_CURRENT_MEMORY,
    RESULT_INVALID_MEMORY_REGION, RESULT_INVALID_NEW_MEMORY_PERMISSION, RESULT_INVALID_SIZE,
    RESULT_OUT_OF_MEMORY, Regions,
};
use crate::mmu;
use crate::process::TLB_FLUSH_RETURN;
use crate::scheduler::{CORE_COUNT, LOWEST_PRIORITY, Scheduler, State, ThreadId};
use crate::service::{Registry, Service};
use crate::sessions::{Outcome, Server, Sessions};
use crate::shared_memory::{SharedMemories, SharedMemoryId};
use crate::sm::Sm;
use crate::symbols::Modules;
use crate::syndrome::{SystemRegister, SystemRegisterAccess};

/// svcExitProcess (`svc 0x7` in libnx svc.s). No arguments, and no return.
pub const SVC_EXIT_PROCESS: u16 = 0x07;

/// svcSetHeapSize (`svc 0x1` in libnx svc.s). X1 is the size. W0 returns a
/// Result code, and X1 the address of the heap.
pub const SVC_SET_HEAP_SIZE: u16 = 0x01;

/// svcGetInfo CoreMask and PriorityMask (Switchbrew SVC page, InfoType).
const INFO_TYPE_CORE_MASK: u32 = 0;
const INFO_TYPE_PRIORITY_MASK: u32 = 1;

/// svcGetInfo TotalMemorySize and UsedMemorySize (Switchbrew SVC page,
/// InfoType).
const INFO_TYPE_TOTAL_MEMORY_SIZE: u32 = 6;
const INFO_TYPE_USED_MEMORY_SIZE: u32 = 7;

/// svcGetInfo SystemResourceSizeTotal and SystemResourceSizeUsed
/// ([3.0.0+], Switchbrew SVC page, InfoType).
const INFO_TYPE_SYSTEM_RESOURCE_SIZE_TOTAL: u32 = 16;
const INFO_TYPE_SYSTEM_RESOURCE_SIZE_USED: u32 = 17;

/// svcGetInfo UserExceptionContextAddress ([5.0.0+], Switchbrew SVC page,
/// InfoType): the address of the process-local region, the thread-local
/// region that the process keeps for user-mode exception handling (Eden
/// svc_info.cpp, GetProcessLocalRegionAddress): the first one of
/// `THREAD_LOCAL_AREA`.
const INFO_TYPE_USER_EXCEPTION_CONTEXT_ADDRESS: u32 = 20;

/// svcGetInfo TotalNonSystemMemorySize and UsedNonSystemMemorySize
/// ([6.0.0+], Switchbrew SVC page, InfoType): the total and used memory
/// without the system resource.
const INFO_TYPE_TOTAL_NON_SYSTEM_MEMORY_SIZE: u32 = 21;
const INFO_TYPE_USED_NON_SYSTEM_MEMORY_SIZE: u32 = 22;

/// The size of svcSetHeapSize is a multiple of 2 MiB (Switchbrew SVC page),
/// and less than 8 GiB: SetHeapSize in Eden
/// (src/core/hle/kernel/svc/svc_physical_memory.cpp) checks it against
/// MainMemorySizeMax, which is 8 GiB (k_memory_layout.h). The Switchbrew
/// SVC page gives a limit of 4 GB for [2.0.0+]. Smac takes the limit of
/// Eden, whose kernel code is newer than the page.
const HEAP_SIZE_ALIGNMENT: u64 = 2 << 20;
const HEAP_SIZE_LIMIT: u64 = 8 << 30;

/// svcSetMemoryPermission (`svc 0x2` in libnx svc.s). X0 is the address,
/// X1 the size and W2 the new permission. W0 returns a Result code.
pub const SVC_SET_MEMORY_PERMISSION: u16 = 0x02;

/// svcSetMemoryAttribute (`svc 0x3` in libnx svc.s). X0 is the address,
/// X1 the size, W2 the mask and W3 the value. W0 returns a Result code.
pub const SVC_SET_MEMORY_ATTRIBUTE: u16 = 0x03;

/// svcSetGpuMemoryAttribute, [S2] on the Switchbrew SVC page. Lichii gives
/// its arguments (svc.cpp, svc 0x80): X0 is the address, X1 the size, W2
/// the mask and W3 the value of GpuAccessible. W0 returns a Result code.
pub const SVC_SET_GPU_MEMORY_ATTRIBUTE: u16 = 0x80;

/// svcMapMemory and svcUnmapMemory (`svc 0x4` and `svc 0x5` in libnx
/// svc.s). X0 is the destination, X1 the source and X2 the size. W0
/// returns a Result code.
pub const SVC_MAP_MEMORY: u16 = 0x04;
pub const SVC_UNMAP_MEMORY: u16 = 0x05;

/// svcMapSharedMemory (`svc 0x13` in libnx svc.s): W0 is the handle of
/// the shared memory, X1 the address, X2 the size and W3 the permission.
/// svcUnmapSharedMemory (`svc 0x14`) takes the first three. W0 returns a
/// Result code.
pub const SVC_MAP_SHARED_MEMORY: u16 = 0x13;
pub const SVC_UNMAP_SHARED_MEMORY: u16 = 0x14;

/// svcSignalEvent (`svc 0x11` in libnx svc.s): W0 is the handle of a
/// writable event. W0 returns a Result code.
pub const SVC_SIGNAL_EVENT: u16 = 0x11;

/// svcClearEvent (`svc 0x12` in libnx svc.s): W0 is the handle of the
/// writable or the readable side of an event. W0 returns a Result code.
pub const SVC_CLEAR_EVENT: u16 = 0x12;

/// svcResetSignal (`svc 0x17` in libnx svc.s): W0 is the handle of a
/// readable event. W0 returns a Result code.
pub const SVC_RESET_SIGNAL: u16 = 0x17;

/// svcCreateTransferMemory (`svc 0x15` in libnx svc.s): X1 is the address,
/// X2 the size and W3 the permission. W0 returns a Result code, and W1 the
/// handle.
pub const SVC_CREATE_TRANSFER_MEMORY: u16 = 0x15;

/// svcQueryMemory (`svc 0x6` in libnx svc.s). X0 is the address of a
/// MemoryInfo struct for the output, and X2 the address to query. W0
/// returns a Result code, and W1 the PageInfo.
pub const SVC_QUERY_MEMORY: u16 = 0x06;

/// The PageInfo that svcQueryMemory gives. The Switchbrew SVC page does
/// not describe it; Ryujinx (Syscall.cs, QueryMemory) and Hydra
/// (kernel.cpp, Kernel::queryMemory) give 0.
const PAGE_INFO: u64 = 0;

/// svcBreak (`svc 0x26` in libnx svc.s). W0 is the BreakReason, X1 the
/// address and X2 the size of its data. W0 returns a Result code.
pub const SVC_BREAK: u16 = 0x26;

/// The BreakReason flag of a break that only notifies a debugger
/// (BreakReason_NotificationOnlyFlag in libnx svc.h).
const BREAK_NOTIFICATION_ONLY: u32 = 1 << 31;

/// The most data of svcBreak that the error shows.
const BREAK_DATA_LIMIT: u64 = 0x40;

/// The most return addresses that a stop report names: X30 and those of
/// the frame chain.
const FRAME_LIMIT: usize = 16;

/// svcArbitrateLock (`svc 0x1a` in libnx svc.s): W0 is the handle of the
/// thread that holds the lock, X1 the address of the lock and W2 the tag of
/// the thread that waits. svcArbitrateUnlock (`svc 0x1b`): X0 is the
/// address. W0 returns a Result code.
pub const SVC_ARBITRATE_LOCK: u16 = 0x1a;
pub const SVC_ARBITRATE_UNLOCK: u16 = 0x1b;

/// svcWaitProcessWideKeyAtomic (`svc 0x1c` in libnx svc.s): X0 is the
/// address of the lock, X1 the key of the condition variable, W2 the tag
/// and X3 the timeout in nanoseconds. W0 returns a Result code.
/// svcSignalProcessWideKey (`svc 0x1d`): X0 is the key and W1 the number of
/// threads to wake, all of them if it is not positive. It returns nothing.
pub const SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC: u16 = 0x1c;
pub const SVC_SIGNAL_PROCESS_WIDE_KEY: u16 = 0x1d;

/// svcWaitForAddress (`svc 0x34` in libnx svc.s): X0 is the address, W1 the
/// ArbitrationType, W2 the value and X3 the timeout in nanoseconds. W0
/// returns a Result code.
pub const SVC_WAIT_FOR_ADDRESS: u16 = 0x34;

/// svcSignalToAddress (`svc 0x35` in libnx svc.s): X0 is the address, W1
/// the SignalType, W2 the value and W3 the number of threads to wake, all
/// of them if it is not positive. W0 returns a Result code.
pub const SVC_SIGNAL_TO_ADDRESS: u16 = 0x35;

/// The SignalTypes Signal and SignalAndIncrementIfEqual of
/// svcSignalToAddress (Switchbrew SVC; the types are 0 Signal, 1
/// SignalAndIncrementIfEqual and 2 SignalAndModifyByWaitingCountIfEqual).
const SIGNAL: u32 = 0;
const SIGNAL_AND_INCREMENT_IF_EQUAL: u32 = 1;
const SIGNAL_AND_MODIFY_BY_WAITING_COUNT_IF_EQUAL: u32 = 2;

/// The ArbitrationType WaitIfEqual of svcWaitForAddress (libnx svc.h; the
/// types are 0 WaitIfLessThan, 1 DecrementAndWaitIfLessThan, 2 WaitIfEqual
/// and, [19.0.0+], 3 WaitIfEqual64).
const ARBITRATION_WAIT_IF_EQUAL: u32 = 2;

/// The ArbitrationType WaitIfEqual64 of svcWaitForAddress: as
/// WaitIfEqual, with the s64 at an 8-byte aligned address and the whole X2
/// (Lichii and Eglantine svc_address_arbiter.cpp and k_address_arbiter.cpp,
/// WaitIfEqual with is_64_bit).
const ARBITRATION_WAIT_IF_EQUAL_64: u32 = 3;

/// The names of the other ArbitrationTypes of svcWaitForAddress, which
/// Smac does not implement, by type (libnx svc.h).
const UNIMPLEMENTED_ARBITRATION_TYPES: [(u32, &str); 2] =
    [(0, "WaitIfLessThan"), (1, "DecrementAndWaitIfLessThan")];

/// The bit of a lock that threads wait for (HandleWaitMask in Eden
/// src/core/hle/kernel/svc_types.h).
const HANDLE_WAIT_MASK: u32 = 1 << 30;

/// The addresses of the kernel: the top 512 GiB of the 64-bit addresses,
/// less 2 MiB (KernelVirtualAddressSpaceBase and End in Eden
/// k_memory_layout.h).
const KERNEL_ADDRESSES: std::ops::Range<u64> = 0u64.wrapping_sub(1 << 39)..u64::MAX - (2 << 20) + 1;

/// The checks of the address of a lock, as in Eden (svc_lock.cpp and
/// svc_condition_variable.cpp): InvalidCurrentMemory for a kernel address,
/// then InvalidAddress for an address that is not 4-byte aligned.
fn check_lock_address(address: u64) -> Option<u32> {
    if KERNEL_ADDRESSES.contains(&address) {
        Some(RESULT_INVALID_CURRENT_MEMORY)
    } else if !address.is_multiple_of(4) {
        Some(RESULT_INVALID_ADDRESS)
    } else {
        None
    }
}

/// svcMapPhysicalMemory (`svc 0x2c` in libnx svc.s). X0 is the address and
/// X1 the size. W0 returns a Result code.
pub const SVC_MAP_PHYSICAL_MEMORY: u16 = 0x2c;

/// svcUnmapPhysicalMemory (`svc 0x2d` in libnx svc.s): X0 is the address and
/// X1 the size. W0 returns a Result code.
pub const SVC_UNMAP_PHYSICAL_MEMORY: u16 = 0x2d;

/// svcGetInfo (`svc 0x29` in libnx svc.s). W1 is the info type, W2 the
/// handle and X3 the info sub-type. W0 returns a Result code, and X1 the
/// info.
pub const SVC_GET_INFO: u16 = 0x29;

/// The pseudo-handle for the current process: CUR_PROCESS_HANDLE in libnx
/// nx/include/switch/kernel/svc.h.
pub const CURRENT_PROCESS_HANDLE: u32 = 0xffff_8001;

/// The svcGetInfo info type RandomEntropy (Switchbrew SVC page).
const INFO_TYPE_RANDOM_ENTROPY: u32 = 11;

/// InvalidCombination (module 1, description 116): Ryujinx
/// src/Ryujinx.Horizon.Common/KernelResult.cs.
const RESULT_INVALID_COMBINATION: u32 = 0xe801;

/// svcCreateThread (`svc 0x8` in libnx svc.s). X1 is the entry, X2 the
/// argument, X3 the stack top, W4 the priority and W5 the processor ID
/// (Switchbrew SVC page). W0 returns a Result code, and W1 the handle.
pub const SVC_CREATE_THREAD: u16 = 0x08;

/// svcStartThread (`svc 0x9` in libnx svc.s). W0 is the thread handle. W0
/// returns a Result code.
pub const SVC_START_THREAD: u16 = 0x09;

/// svcGetThreadPriority (`svc 0xc` in libnx svc.s). W1 is the thread
/// handle. W0 returns a Result code, and W1 the priority.
pub const SVC_GET_THREAD_PRIORITY: u16 = 0x0c;

/// svcSetThreadCoreMask (`svc 0xf` in libnx svc.s). W0 is the thread
/// handle, W1 the ideal core and X2 the affinity mask. W0 returns a Result
/// code.
pub const SVC_SET_THREAD_CORE_MASK: u16 = 0x0f;

/// svcGetThreadCoreMask (`svc 0xe` in libnx svc.s).
pub const SVC_GET_THREAD_CORE_MASK: u16 = 0x0e;

/// svcSynchronizePreemptionState (`svc 0x36` in libnx svc.s). No
/// arguments, and no return.
pub const SVC_SYNCHRONIZE_PREEMPTION_STATE: u16 = 0x36;

/// The u16 count of the thread local region that is not 0 while the thread
/// disables its preemption, and the u16 flag that the kernel sets when it
/// pinned the thread instead of preempting it (Switchbrew Thread Local
/// Region: DisableCounter at 0x100 and InterruptFlag at 0x102; Eden
/// KThread::GetUserDisableCount and SetInterruptFlag).
const TLS_DISABLE_COUNT: u64 = 0x100;
const TLS_INTERRUPT_FLAG: u64 = 0x102;

/// svcSetThreadPriority (`svc 0xd` in libnx svc.s). W0 is the thread
/// handle and W1 the priority. W0 returns a Result code.
pub const SVC_SET_THREAD_PRIORITY: u16 = 0x0d;

/// svcGetCurrentProcessorNumber (`svc 0x10` in libnx svc.s). No input. W0
/// returns the core of the thread.
pub const SVC_GET_CURRENT_PROCESSOR_NUMBER: u16 = 0x10;

/// svcGetThreadId (`svc 0x25` in libnx svc.s). W1 is the thread handle. W0
/// returns a Result code, and X1 the thread ID.
pub const SVC_GET_THREAD_ID: u16 = 0x25;

/// svcExitThread (`svc 0xa` in libnx svc.s). No arguments, and no return.
pub const SVC_EXIT_THREAD: u16 = 0x0a;

/// The pseudo-handle for the current thread: CUR_THREAD_HANDLE in libnx
/// nx/include/switch/kernel/svc.h.
pub const CURRENT_THREAD_HANDLE: u32 = 0xffff_8000;

/// The processor ID of svcCreateThread for the default core of the process
/// (Switchbrew SVC page, CreateThread). svcSetThreadCoreMask takes it as
/// the ideal core, and also -1 for no ideal core and -3 to keep the ideal
/// core (IdealCoreUseProcessValue, IdealCoreDontCare and IdealCoreNoUpdate
/// in Eden src/core/hle/kernel/svc_types.h).
const DEFAULT_PROCESSOR: i32 = -2;
const IDEAL_CORE_DONT_CARE: i32 = -1;
const IDEAL_CORE_NO_UPDATE: i32 = -3;

/// svcWaitSynchronization (`svc 0x18` in libnx svc.s). X1 is the address
/// of the handles, W2 their number and X3 the timeout in nanoseconds
/// (Switchbrew SVC page). W0 returns a Result code, and W1 the index of the
/// handle whose object signaled.
pub const SVC_WAIT_SYNCHRONIZATION: u16 = 0x18;

/// svcCancelSynchronization (`svc 0x19` in libnx svc.s): W0 is the handle of
/// a thread. W0 returns a Result code.
pub const SVC_CANCEL_SYNCHRONIZATION: u16 = 0x19;

/// The Result Cancelled of the kernel (Eden svc_results.h, ResultCancelled:
/// module 1, description 118).
const RESULT_CANCELLED: u32 = 118 << 9 | 1;

/// The most handles that svcWaitSynchronization takes (Switchbrew SVC page:
/// "Works with HandlesNum <= 0x40").
const WAIT_HANDLE_LIMIT: u32 = 0x40;

/// svcSleepThread (`svc 0xb` in libnx svc.s). X0 is the time in
/// nanoseconds, or a yield type: 0, -1 or -2 (Switchbrew SVC page). It
/// has no output.
pub const SVC_SLEEP_THREAD: u16 = 0x0b;

/// svcCloseHandle (`svc 0x16` in libnx svc.s). W0 is the handle. W0
/// returns a Result code.
pub const SVC_CLOSE_HANDLE: u16 = 0x16;

/// svcConnectToNamedPort (`svc 0x1f` in libnx svc.s). X1 is the address of
/// the port name. W0 returns a Result code, and W1 the session handle.
pub const SVC_CONNECT_TO_NAMED_PORT: u16 = 0x1f;

/// svcSendSyncRequest (`svc 0x21` in libnx svc.s). W0 is the session
/// handle, and the message is at the start of the thread-local region.
/// W0 returns a Result code.
pub const SVC_SEND_SYNC_REQUEST: u16 = 0x21;

/// Kernel Result code InvalidEnumValue (module 1, description 120), from
/// Ryujinx src/Ryujinx.Horizon.Common/KernelResult.cs.
pub const RESULT_INVALID_ENUM_VALUE: u32 = 120 << 9 | 1;

/// Kernel Result codes (module 1) from Ryujinx
/// src/Ryujinx.Horizon.Common/KernelResult.cs: OutOfResource (103),
/// HandleTableFull (105), InvalidHandle (114), MaximumExceeded (119) and
/// PortRemoteClosed (123).
pub const RESULT_OUT_OF_RESOURCE: u32 = 103 << 9 | 1;
pub const RESULT_HANDLE_TABLE_FULL: u32 = 105 << 9 | 1;
pub const RESULT_INVALID_HANDLE: u32 = 114 << 9 | 1;
pub const RESULT_MAXIMUM_EXCEEDED: u32 = 119 << 9 | 1;
pub const RESULT_PORT_REMOTE_CLOSED: u32 = 123 << 9 | 1;

/// Kernel Result codes (module 1) from Ryujinx
/// src/Ryujinx.Horizon.Common/KernelResult.cs: ThreadTerminating (59, the
/// 0x7601 "Thread termination requested" of the Switchbrew SVC page),
/// InvalidPriority (112), InvalidCpuCore (113), UserCopyFailed (115),
/// TimedOut (117) and InvalidState (125). The Switchbrew SVC page gives
/// 0xe601 and 0xea01 for svcWaitSynchronization: an invalid address and a
/// timeout.
pub const RESULT_THREAD_TERMINATING: u32 = 59 << 9 | 1;
pub const RESULT_INVALID_PRIORITY: u32 = 112 << 9 | 1;
pub const RESULT_INVALID_CPU_CORE: u32 = 113 << 9 | 1;
pub const RESULT_USER_COPY_FAILED: u32 = 115 << 9 | 1;
pub const RESULT_TIMED_OUT: u32 = 117 << 9 | 1;
pub const RESULT_INVALID_STATE: u32 = 125 << 9 | 1;

pub use crate::memory_map::RESULT_LIMIT_REACHED;

/// The longest port name, with its zero byte, that svcConnectToNamedPort
/// reads: Ryujinx (Syscall.cs, ConnectToNamedPort).
const PORT_NAME_SIZE: usize = 12;

/// The process ID that the kernel gives the process: the first process ID
/// that Ryujinx gives (KernelConstants.cs, InitialProcessId).
pub const PROCESS_ID: u64 = 0x51;

/// svcOutputDebugString (`svc 0x27` in libnx svc.s). X0 is the address of
/// the text and X1 its size in bytes. W0 returns a Result code.
pub const SVC_OUTPUT_DEBUG_STRING: u16 = 0x27;

/// The Horizon Result code for success.
pub const RESULT_SUCCESS: u32 = 0;

/// The kernel reads guest buffers in pieces of this size, so that the size
/// that the guest gives cannot make the host allocate more memory than the
/// guest can read.
const READ_CHUNK: usize = 4096;

/// The kernel keeps the first `DEBUG_TEXT_LIMIT` bytes of each
/// svcOutputDebugString text and does not read the rest, so that a large
/// size cannot make the host hold much memory.
pub const DEBUG_TEXT_LIMIT: u64 = 64 * 1024;

/// The number of texts that `Kernel::debug_output` keeps.
pub const DEBUG_OUTPUT_HISTORY: usize = 64;

/// The number of SVCs that `Kernel::svc_history` keeps.
pub const SVC_HISTORY: usize = 64;

/// An SVC as the kernel received it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SvcCall {
    pub number: u16,
    /// X0 to X7 at the SVC.
    pub args: [u64; 8],
}

/// Guest memory as EL0 sees it.
pub trait UserMemory {
    /// Copies the bytes at the guest virtual address `va` into `bytes`.
    /// Returns [`Error::InvalidUserAddress`] if EL0 cannot read all of them.
    fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error>;

    /// Copies `bytes` to the guest virtual address `va`. Returns
    /// [`Error::InvalidUserWrite`] if EL0 cannot write all of them.
    fn write(&self, va: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Copies `bytes` to the guest virtual address `va` through a mapping
    /// of a service, whatever the access of EL0: for memory that the
    /// service maps itself, as transfer memory that the process locked.
    /// Returns [`Error::InvalidUserWrite`] if a page is not mapped.
    fn write_mapped(&self, va: u64, bytes: &[u8]) -> Result<(), Error>;

    /// The memory info for `va` in the memory map of the process.
    fn query(&self, va: u64) -> MemoryInfo;

    /// svcSetMemoryPermission for `size` bytes at `va`: changes the
    /// memory map and the page tables, and gives the Result code.
    fn set_permission(&self, va: u64, size: u64, permission: Permission) -> Result<u32, Error>;

    /// svcSetHeapSize with a `size` that is a multiple of 2 MiB: changes
    /// the memory map, the page tables and the memory of the heap, and
    /// gives the Result code.
    fn set_heap_size(&self, size: u64) -> Result<u32, Error>;

    /// The size of the heap.
    fn heap_size(&self) -> u64;

    /// svcSetMemoryAttribute for `size` bytes at `va`: changes the
    /// attributes in `mask` to their values in `value`, and gives the
    /// Result code.
    fn set_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error>;

    /// svcSetGpuMemoryAttribute for `size` bytes at `va`: changes
    /// GpuAccessible in `mask` to its value in `value`, and gives the
    /// Result code.
    fn set_gpu_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error>;

    /// svcMapMemory of `size` bytes from `src` to `dst`: changes the memory
    /// map and the page tables, and gives the Result code.
    fn map_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error>;

    /// svcUnmapMemory of `size` bytes mapped from `src` to `dst`.
    fn unmap_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error>;

    /// Creates the memory of a shared memory object: `size` bytes, a
    /// multiple of the 4 KiB page size, that are zero.
    fn create_shared_memory(&self, size: u64) -> Result<SharedMemoryId, Error>;

    /// Copies `bytes` into shared memory `id` at `offset`.
    fn write_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error>;

    /// The memory part of svcMapSharedMemory: maps all of shared memory
    /// `id`, `size` bytes, at `va` with `permission`, and gives the Result
    /// code. The kernel checked the arguments and the object.
    fn map_shared_memory(
        &self,
        id: SharedMemoryId,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error>;

    /// The memory part of svcUnmapSharedMemory: unmaps shared memory `id`,
    /// `size` bytes, from `va`, and gives the Result code.
    fn unmap_shared_memory(&self, id: SharedMemoryId, va: u64, size: u64) -> Result<u32, Error>;

    /// Writes `words` to shared memory `id` at `offset`, a multiple of 8,
    /// while the guest can read them: each word that changes with one
    /// atomic 64-bit store with release order, from the highest address to
    /// the lowest (`GuestMemory::update_words`). A guest that reads a word
    /// with acquire order then sees the words after it.
    fn update_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        words: &[u64],
    ) -> Result<(), Error>;

    /// The memory part of svcCreateTransferMemory: locks `size` bytes at
    /// `va` with `permission` for the process, and gives the Result code.
    fn lock_transfer_memory(
        &self,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error>;

    /// Unlocks the memory of a transfer memory that closed, and gives the
    /// Result code.
    fn unlock_transfer_memory(&self, va: u64, size: u64) -> Result<u32, Error>;

    /// The memory part of svcMapPhysicalMemory: maps new zero memory at the
    /// free pages of `size` bytes at `va`, at most `available` bytes, and
    /// gives the Result code. The kernel checked the arguments.
    fn map_physical_memory(&self, va: u64, size: u64, available: u64) -> Result<u32, Error>;

    /// The memory part of svcUnmapPhysicalMemory: unmaps the memory of
    /// svcMapPhysicalMemory in the `size` bytes at `va`, and gives the
    /// Result code. The kernel checked the arguments.
    fn unmap_physical_memory(&self, va: u64, size: u64) -> Result<u32, Error>;

    /// The size of the memory that svcMapPhysicalMemory mapped.
    fn physical_memory_size(&self) -> u64;

    /// The u32 at `va`, which EL0 can read, with one atomic load.
    /// `InvalidUserAddress` if EL0 cannot read it or `va` is not 4-byte
    /// aligned.
    fn load_u32(&self, va: u64) -> Result<u32, Error>;

    /// Changes the u32 at `va`, which EL0 can write, to `change(old)` in
    /// one atomic step, and gives the old value
    /// (`GuestMemory::update_u32`). `InvalidUserWrite` if EL0 cannot write
    /// it or `va` is not 4-byte aligned.
    fn update_u32(&self, va: u64, change: &mut dyn FnMut(u32) -> u32) -> Result<u32, Error>;
}

impl<T: UserMemory + ?Sized> UserMemory for &T {
    fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error> {
        (**self).read(va, bytes)
    }

    fn write(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
        (**self).write(va, bytes)
    }

    fn write_mapped(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
        (**self).write_mapped(va, bytes)
    }

    fn query(&self, va: u64) -> MemoryInfo {
        (**self).query(va)
    }

    fn set_permission(&self, va: u64, size: u64, permission: Permission) -> Result<u32, Error> {
        (**self).set_permission(va, size, permission)
    }

    fn set_heap_size(&self, size: u64) -> Result<u32, Error> {
        (**self).set_heap_size(size)
    }

    fn heap_size(&self) -> u64 {
        (**self).heap_size()
    }

    fn set_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error> {
        (**self).set_attribute(va, size, mask, value)
    }

    fn set_gpu_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error> {
        (**self).set_gpu_attribute(va, size, mask, value)
    }

    fn map_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error> {
        (**self).map_memory(dst, src, size)
    }

    fn unmap_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error> {
        (**self).unmap_memory(dst, src, size)
    }

    fn create_shared_memory(&self, size: u64) -> Result<SharedMemoryId, Error> {
        (**self).create_shared_memory(size)
    }

    fn write_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        (**self).write_shared_memory(id, offset, bytes)
    }

    fn map_shared_memory(
        &self,
        id: SharedMemoryId,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error> {
        (**self).map_shared_memory(id, va, size, permission)
    }

    fn unmap_shared_memory(&self, id: SharedMemoryId, va: u64, size: u64) -> Result<u32, Error> {
        (**self).unmap_shared_memory(id, va, size)
    }

    fn update_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        words: &[u64],
    ) -> Result<(), Error> {
        (**self).update_shared_memory(id, offset, words)
    }

    fn lock_transfer_memory(
        &self,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error> {
        (**self).lock_transfer_memory(va, size, permission)
    }

    fn unlock_transfer_memory(&self, va: u64, size: u64) -> Result<u32, Error> {
        (**self).unlock_transfer_memory(va, size)
    }

    fn map_physical_memory(&self, va: u64, size: u64, available: u64) -> Result<u32, Error> {
        (**self).map_physical_memory(va, size, available)
    }

    fn unmap_physical_memory(&self, va: u64, size: u64) -> Result<u32, Error> {
        (**self).unmap_physical_memory(va, size)
    }

    fn physical_memory_size(&self) -> u64 {
        (**self).physical_memory_size()
    }

    fn load_u32(&self, va: u64) -> Result<u32, Error> {
        (**self).load_u32(va)
    }

    fn update_u32(&self, va: u64, change: &mut dyn FnMut(u32) -> u32) -> Result<u32, Error> {
        (**self).update_u32(va, change)
    }
}

/// The trace lines that the kernel writes. `Kernel::new` reads them from
/// the environment: `SMAC_TRACE_SVC=1` writes a line for each SVC, and
/// `SMAC_TRACE_IPC=1` a line for each IPC request. On the standard error,
/// each line starts with the seconds since the kernel started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    pub svc: bool,
    pub ipc: bool,
}

impl Trace {
    pub fn from_env() -> Trace {
        Trace::from_variables(|name| std::env::var_os(name))
    }

    /// The trace for the environment variables that `variable` gives.
    fn from_variables(variable: impl Fn(&str) -> Option<OsString>) -> Trace {
        let on = |name| variable(name).is_some_and(|value| value == "1");
        Trace {
            svc: on("SMAC_TRACE_SVC"),
            ipc: on("SMAC_TRACE_IPC"),
        }
    }
}

/// The trace line for an SVC: its number, its name if the kernel
/// implements it, and X0 to X3.
pub fn svc_trace_line(call: &SvcCall) -> String {
    let name = svc_name(call.number).unwrap_or("?");
    let [x0, x1, x2, x3, ..] = call.args;
    format!(
        "svc {:#04x} {name} x0={x0:#x} x1={x1:#x} x2={x2:#x} x3={x3:#x}",
        call.number
    )
}

/// The name of an SVC that the kernel implements, from the Switchbrew SVC
/// page.
fn svc_name(number: u16) -> Option<&'static str> {
    Some(match number {
        SVC_SET_HEAP_SIZE => "SetHeapSize",
        SVC_SET_MEMORY_PERMISSION => "SetMemoryPermission",
        SVC_SET_MEMORY_ATTRIBUTE => "SetMemoryAttribute",
        SVC_SET_GPU_MEMORY_ATTRIBUTE => "SetGpuMemoryAttribute",
        SVC_MAP_MEMORY => "MapMemory",
        SVC_UNMAP_MEMORY => "UnmapMemory",
        SVC_QUERY_MEMORY => "QueryMemory",
        SVC_MAP_SHARED_MEMORY => "MapSharedMemory",
        SVC_UNMAP_SHARED_MEMORY => "UnmapSharedMemory",
        SVC_CREATE_TRANSFER_MEMORY => "CreateTransferMemory",
        SVC_RESET_SIGNAL => "ResetSignal",
        SVC_SIGNAL_EVENT => "SignalEvent",
        SVC_CLEAR_EVENT => "ClearEvent",
        SVC_EXIT_PROCESS => "ExitProcess",
        SVC_CREATE_THREAD => "CreateThread",
        SVC_START_THREAD => "StartThread",
        SVC_GET_THREAD_PRIORITY => "GetThreadPriority",
        SVC_GET_THREAD_ID => "GetThreadId",
        SVC_SET_THREAD_PRIORITY => "SetThreadPriority",
        SVC_GET_CURRENT_PROCESSOR_NUMBER => "GetCurrentProcessorNumber",
        SVC_SET_THREAD_CORE_MASK => "SetThreadCoreMask",
        SVC_GET_THREAD_CORE_MASK => "GetThreadCoreMask",
        SVC_SYNCHRONIZE_PREEMPTION_STATE => "SynchronizePreemptionState",
        SVC_EXIT_THREAD => "ExitThread",
        SVC_WAIT_SYNCHRONIZATION => "WaitSynchronization",
        SVC_CANCEL_SYNCHRONIZATION => "CancelSynchronization",
        SVC_SLEEP_THREAD => "SleepThread",
        SVC_CLOSE_HANDLE => "CloseHandle",
        SVC_CONNECT_TO_NAMED_PORT => "ConnectToNamedPort",
        SVC_SEND_SYNC_REQUEST => "SendSyncRequest",
        SVC_OUTPUT_DEBUG_STRING => "OutputDebugString",
        SVC_GET_INFO => "GetInfo",
        SVC_MAP_PHYSICAL_MEMORY => "MapPhysicalMemory",
        SVC_UNMAP_PHYSICAL_MEMORY => "UnmapPhysicalMemory",
        SVC_BREAK => "Break",
        SVC_ARBITRATE_LOCK => "ArbitrateLock",
        SVC_ARBITRATE_UNLOCK => "ArbitrateUnlock",
        SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC => "WaitProcessWideKeyAtomic",
        SVC_WAIT_FOR_ADDRESS => "WaitForAddress",
        SVC_SIGNAL_TO_ADDRESS => "SignalToAddress",
        SVC_SIGNAL_PROCESS_WIDE_KEY => "SignalProcessWideKey",
        SVC_RETURN_TO_LOADER => "ReturnToLoader (Smac)",
        _ => return None,
    })
}

/// EL1h with D, A, I and F masked: the state of a vCPU at the EL1 code that
/// enters a thread.
const CPSR_EL1H: u64 = 0x3c5;

/// The main thread, which the loader starts.
pub const MAIN_THREAD: ThreadId = ThreadId(1);

/// An object that a thread can wait for with svcWaitSynchronization: a
/// thread, which signals when it exits, or an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waitable {
    Thread(ThreadId),
    Event(EventId),
}

/// A wait for a lock or a condition variable of the process. Each is a u32
/// in user memory (Switchbrew SVC page, ArbitrateLock and
/// WaitProcessWideKeyAtomic; Eden k_condition_variable.cpp).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arbitration {
    /// The thread waits for the lock at `address` that `owner` holds, to
    /// take it with its tag `tag`, the handle of the thread.
    Lock {
        address: u64,
        tag: u32,
        owner: ThreadId,
    },
    /// The thread waits for a signal of the condition variable `key`, then
    /// for the lock at `address`.
    ConditionVariable { key: u64, address: u64, tag: u32 },
    /// The thread waits for a signal to `address` (svcWaitForAddress).
    Address { address: u64 },
}

/// The kernel data of a thread.
struct Thread {
    /// The context of the thread while no core runs it.
    context: Option<ThreadContext>,
    /// When a waiting thread wakes, if no object signals first.
    deadline: Option<Instant>,
    /// The objects that a thread in svcWaitSynchronization waits for, in
    /// the order of its handles.
    waits_for: Option<Vec<Waitable>>,
    /// The lock or the condition variable that the thread waits for.
    arbitration: Option<Arbitration>,
    /// When the thread began its wait, as an order among the waits.
    wait_order: u64,
    /// The address of the thread-local region.
    tls: u64,
    /// The number of handles that name the thread. The kernel frees a
    /// thread without handles that exited or never started.
    handles: u32,
    /// True after svcCancelSynchronization of a thread that did not wait in
    /// svcWaitSynchronization: its next one gives Cancelled.
    wait_cancelled: bool,
    /// True while the thread waits for a deferred request
    /// (`Context::defer`): it sends the request again when it wakes, so
    /// its wake leaves its registers as they are.
    restarts: bool,
}

/// What a core does after an SVC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// The thread continues.
    Continue,
    /// The thread stopped running (it waits, yields or exited), and the
    /// kernel saved its context: the core runs another thread.
    Switch,
    /// The process ended.
    Stop,
}

/// A function that gets lines of text.
type Sink = Box<dyn FnMut(&str) + Send>;

/// The kernel of one process: it handles the SVCs of the process.
pub struct Kernel<M> {
    memory: M,
    scheduler: Scheduler,
    threads: BTreeMap<ThreadId, Thread>,
    /// The ID of the next thread.
    next_thread: u64,
    /// The order of the next wait.
    next_wait: u64,
    /// How the run ended: set once, by the first core that ends it.
    outcome: Option<Result<(), Error>>,
    /// The context of the thread that ended the process.
    exit_context: Option<ThreadContext>,
    /// The cores that must stop their running thread for a thread of a
    /// higher priority.
    preempt: Vec<usize>,
    /// The thread that each core keeps although a thread of a higher
    /// priority waits, because the thread disabled its preemption (Eden
    /// KProcess::PinCurrentThread).
    pinned: [Option<ThreadId>; CORE_COUNT],
    /// The settings of the process. The core of the main thread is also the
    /// core of processor ID -2 (`DEFAULT_PROCESSOR`).
    settings: ProcessSettings,
    /// True after a change that a waiting core or the timer must see: a
    /// thread became runnable, or a thread got a deadline.
    wakeup: bool,
    handles: HandleTable,
    sessions: Sessions,
    registry: Registry,
    shared_memories: SharedMemories,
    debug_output: VecDeque<String>,
    exited: bool,
    svc_history: VecDeque<SvcCall>,
    trace: Trace,
    trace_sink: Sink,
    /// Gets each text from svcOutputDebugString, if set.
    debug_sink: Option<Sink>,
    /// The modules of the process, for the stop reports.
    modules: Modules,
    /// The last warnings of the services, and where they also go.
    warnings: VecDeque<String>,
    warning_sink: Option<Sink>,
    clock: Clock,
    /// The RandomEntropy of svcGetInfo: random bytes from the host, read at
    /// the first request.
    entropy: Option<[u64; 4]>,
    tasks: Vec<PeriodicTask>,
    hid_input: hid::Input,
    /// The state of the applet of appletOE.
    applet: crate::am::Applet,
    nfc_reader: crate::nfp::Reader,
    events: Events,
    screen: Screen,
}

/// What a periodic task can use: the memory of the process, the shared
/// memory and the events of the services.
pub struct TaskContext<'a> {
    memory: &'a dyn UserMemory,
    shared_memories: &'a SharedMemories,
    events: &'a mut Events,
    /// The warnings of the tasks, which the kernel records after them.
    warnings: Vec<String>,
    /// The time since the process started, when the tasks began.
    uptime: std::time::Duration,
}

impl TaskContext<'_> {
    /// Copies the bytes at the guest virtual address `address` into
    /// `bytes`.
    pub fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        self.memory.read(address, bytes)
    }

    /// Copies `bytes` to the guest virtual address `address` through a
    /// mapping of a service, as `UserMemory::write_mapped` does.
    pub fn write_mapped(&self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.memory.write_mapped(address, bytes)
    }

    /// Signals the event `id`: the threads that wait for it wake after the
    /// tasks.
    pub fn signal_event(&mut self, id: EventId) {
        self.events.signal(id);
    }

    pub fn clear_event(&mut self, id: EventId) {
        self.events.reset(id);
    }

    /// Writes a warning, as a service does.
    pub fn warn(&mut self, text: String) {
        self.warnings.push(text);
    }

    /// Writes `words` at `offset` of the shared memory `name`, as
    /// `UserMemory::update_shared_memory` does. False if no service has
    /// created that shared memory yet.
    pub fn update_shared_memory(
        &self,
        name: &str,
        offset: u64,
        words: &[u64],
    ) -> Result<bool, Error> {
        let Some(shared) = self.shared_memories.get(name) else {
            return Ok(false);
        };
        self.memory.update_shared_memory(shared.id, offset, words)?;
        Ok(true)
    }
}

/// The GPU of a task reads guest memory as the program and writes it
/// through the mapping of a service, as the null GPU of nvdrv does.
impl crate::null_gpu::GpuMemory for TaskContext<'_> {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        TaskContext::read(self, address, bytes)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.write_mapped(address, bytes)
    }

    fn warn(&mut self, text: String) {
        TaskContext::warn(self, text);
    }

    fn uptime(&self) -> std::time::Duration {
        self.uptime
    }
}

/// A task that the timer of the run calls at a fixed period, for example
/// the update of the controllers in the shared memory of hid. An error
/// ends the run.
pub type Task = Box<dyn FnMut(&mut TaskContext<'_>) -> Result<(), Error> + Send>;

struct PeriodicTask {
    period: Duration,
    /// When the task runs next.
    next: Instant,
    run: Task,
}

impl<M: UserMemory> Kernel<M> {
    /// The kernel of a process with `settings`, whose main thread runs on
    /// its core.
    ///
    /// The registry has the services that do not depend on the program:
    /// time:u, pl:u, set:sys, lm, aoc:u, aud:u, auddmg:u, audsmx:u, hwopus,
    /// nifm:a, nifm:s and nifm:u (offline), acc:u0, appletOE with the
    /// vertical sync task of its graphics and the sync point server task,
    /// hid with
    /// its update task, nfp:user with the task of its reader, and nvdrv.
    pub fn new(memory: M, settings: ProcessSettings) -> Kernel<M> {
        let mut registry = Registry::default();
        crate::time::register(&mut registry);
        registry.register::<crate::lm::Lm>();
        registry.register::<crate::aoc::AddOnContentManager>();
        let audio_task = crate::audio::register(&mut registry);
        registry.register::<crate::hwopus::HardwareOpusDecoderManager>();
        registry.register::<crate::ectx::WriterForApplication>();
        registry.register::<crate::pctl::ParentalControlServiceFactory<0>>();
        registry.register::<crate::pctl::ParentalControlServiceFactory<1>>();
        registry.register::<crate::pctl::ParentalControlServiceFactory<2>>();
        registry.register::<crate::pctl::ParentalControlServiceFactory<3>>();
        registry.register::<crate::nifm::StaticService<0>>();
        registry.register::<crate::nifm::StaticService<1>>();
        registry.register::<crate::nifm::StaticService<2>>();
        crate::bsd::register(&mut registry);
        registry.register::<crate::nsd::Manager<0>>();
        registry.register::<crate::nsd::Manager<1>>();
        registry.register::<crate::prepo::PlayReport<0>>();
        registry.register::<crate::prepo::PlayReport<1>>();
        registry.register::<crate::prepo::PlayReport<2>>();
        registry.register::<crate::prepo::PlayReport<3>>();
        registry.register::<crate::prepo::PlayReport<4>>();
        registry.register::<crate::ssl::SslService<0>>();
        registry.register::<crate::ssl::SslService<1>>();
        let screen = Screen::default();
        let graphics = crate::gsv::Graphics {
            screen: screen.clone(),
            ..crate::gsv::Graphics::default()
        };
        let nvmap = graphics.nvmap.clone();
        let vsync_task = graphics.vsync.task();
        let syncpt_task = graphics.syncpt_server.task(&graphics.syncpoints);
        let gpu_task = graphics.gpu_task();
        let applet = crate::am::Applet::new(graphics);
        crate::acc::register(&mut registry, applet.account());
        crate::am::register(&mut registry, &applet);
        registry.register::<crate::pl::PlatformServiceManager>();
        registry.register::<crate::set_sys::SystemSettingsServer>();
        let hid_input = hid::Input::default();
        let hid_task = hid::register(&mut registry, &hid_input);
        let nfc_reader = crate::nfp::Reader::default();
        let nfp_task = crate::nfp::register(&mut registry, &nfc_reader, &hid_input);
        crate::nvdrv::register(&mut registry, applet.graphics());
        let display = crate::vi::Display::default();
        crate::vi::register(&mut registry, &display);
        let compositor = compositor::task(&display, &nvmap, &screen);
        let core = settings.main_thread_core;
        let mut scheduler = Scheduler::default();
        scheduler.add(MAIN_THREAD, settings.main_thread_priority, core);
        scheduler.make_runnable(MAIN_THREAD);
        scheduler.take_next(core);
        let main_thread = Thread {
            context: None,
            deadline: None,
            waits_for: None,
            arbitration: None,
            wait_order: 0,
            tls: MAIN_THREAD_TLS,
            handles: 1,
            wait_cancelled: false,
            restarts: false,
        };
        let mut kernel = Kernel {
            memory,
            scheduler,
            threads: BTreeMap::from([(MAIN_THREAD, main_thread)]),
            next_thread: MAIN_THREAD.0 + 1,
            next_wait: 0,
            outcome: None,
            exit_context: None,
            preempt: Vec::new(),
            pinned: [None; CORE_COUNT],
            settings,
            wakeup: false,
            handles: HandleTable::new(MAIN_THREAD),
            sessions: Sessions::default(),
            registry,
            shared_memories: SharedMemories::default(),
            debug_output: VecDeque::new(),
            exited: false,
            svc_history: VecDeque::new(),
            trace: Trace::from_env(),
            trace_sink: {
                let start = Instant::now();
                Box::new(move |line| eprintln!("{}", timed_line(start.elapsed(), line)))
            },
            debug_sink: None,
            modules: Modules::default(),
            warnings: VecDeque::new(),
            warning_sink: None,
            clock: Clock::new(settings.console.counter_frequency()),
            entropy: None,
            tasks: Vec::new(),
            hid_input,
            applet,
            nfc_reader,
            events: Events::default(),
            screen,
        };
        kernel.add_periodic_task(hid::UPDATE_PERIOD, hid_task);
        kernel.add_periodic_task(crate::nfp::READER_PERIOD, nfp_task);
        kernel.add_periodic_task(compositor::VSYNC_PERIOD, compositor);
        kernel.add_periodic_task(compositor::VSYNC_PERIOD, vsync_task);
        kernel.add_periodic_task(crate::gsv::SYNCPT_POLL_PERIOD, syncpt_task);
        kernel.add_periodic_task(crate::audio::AUDIO_FRAME_PERIOD, audio_task);
        kernel.add_periodic_task(crate::gsv::GPU_PERIOD, gpu_task);
        kernel
    }

    /// The screen of the process, where the compositor sends its frames.
    pub fn screen(&self) -> Screen {
        self.screen.clone()
    }

    /// The controller input of hid, which a host input source sets.
    pub fn hid_input(&self) -> hid::Input {
        self.hid_input.clone()
    }

    /// The applet of appletOE, whose console mode the host sets.
    pub fn applet(&self) -> crate::am::Applet {
        self.applet.clone()
    }

    /// The NFC reader of nfp:user, on which the host puts an amiibo.
    pub fn nfc_reader(&self) -> crate::nfp::Reader {
        self.nfc_reader.clone()
    }

    /// Adds `task`, which the timer of the run calls each `period`, the
    /// first time one period from now.
    pub fn add_periodic_task(&mut self, period: Duration, task: Task) {
        self.tasks.push(PeriodicTask {
            period,
            next: Instant::now() + period,
            run: task,
        });
    }

    /// Runs the periodic tasks that are due at `now`. A task runs once
    /// even if it is late by more periods, and then runs again one period
    /// after the time it was due, or one period after `now` if that time
    /// passed too. Then the threads that wait for the events that the tasks
    /// signaled wake.
    pub fn run_due_tasks(&mut self, now: Instant) -> Result<(), Error> {
        let mut context = TaskContext {
            memory: &self.memory,
            shared_memories: &self.shared_memories,
            events: &mut self.events,
            warnings: Vec::new(),
            uptime: self.clock.elapsed(),
        };
        for task in self.tasks.iter_mut().filter(|task| task.next <= now) {
            (task.run)(&mut context)?;
            task.next += task.period;
            if task.next <= now {
                task.next = now + task.period;
            }
        }
        let warnings = context.warnings;
        for warning in warnings {
            self.record_warning(warning);
        }
        for event in self.events.take_newly_signaled() {
            self.wake_waiters(Waitable::Event(event));
        }
        Ok(())
    }

    /// When the next periodic task is due.
    pub fn next_task(&self) -> Option<Instant> {
        self.tasks.iter().map(|task| task.next).min()
    }

    /// Writes the trace lines that `trace` turns on to `sink` instead of
    /// standard error.
    pub fn set_trace(&mut self, trace: Trace, sink: impl FnMut(&str) + Send + 'static) {
        self.trace = trace;
        self.trace_sink = Box::new(sink);
    }

    /// The services that sm: GetServiceHandle can open.
    pub fn registry_mut(&mut self) -> &mut Registry {
        &mut self.registry
    }

    /// The last `SVC_HISTORY` SVCs, oldest first. It includes an SVC that
    /// failed.
    pub fn svc_history(&self) -> &VecDeque<SvcCall> {
        &self.svc_history
    }

    fn record(&mut self, call: SvcCall) {
        push_bounded(&mut self.svc_history, call, SVC_HISTORY);
    }

    /// The last `DEBUG_OUTPUT_HISTORY` texts from svcOutputDebugString,
    /// oldest first. Each has at most the first `DEBUG_TEXT_LIMIT` bytes
    /// of the text, and bytes that are not UTF-8 become U+FFFD.
    pub fn debug_output(&self) -> &VecDeque<String> {
        &self.debug_output
    }

    /// Gives each text from svcOutputDebugString to `sink` too, when the
    /// program outputs it.
    pub fn set_debug_sink(&mut self, sink: impl FnMut(&str) + Send + 'static) {
        self.debug_sink = Some(Box::new(sink));
    }

    fn record_debug_text(&mut self, text: String) {
        if let Some(sink) = self.debug_sink.as_mut() {
            sink(&text);
        }
        push_bounded(&mut self.debug_output, text, DEBUG_OUTPUT_HISTORY);
    }

    /// The last `DEBUG_OUTPUT_HISTORY` warnings of the services, oldest
    /// first.
    pub fn warnings(&self) -> &VecDeque<String> {
        &self.warnings
    }

    /// Gives each warning of the services to `sink` too.
    pub fn set_warning_sink(&mut self, sink: impl FnMut(&str) + Send + 'static) {
        self.warning_sink = Some(Box::new(sink));
    }

    fn record_warning(&mut self, text: String) {
        if let Some(sink) = self.warning_sink.as_mut() {
            sink(&text);
        }
        push_bounded(&mut self.warnings, text, DEBUG_OUTPUT_HISTORY);
    }

    /// True after the process ended: with svcExitProcess, with a return to
    /// the loader, or when its last started thread exited.
    pub fn exited(&self) -> bool {
        self.exited
    }

    fn set_memory_permission(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let permission = Permission(vcpu.reg(Reg::x(2))? as u32);
        let result = self.memory.set_permission(address, size, permission)?;
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// The used memory of the process (svcGetInfo UsedMemorySize): the
    /// heap, the code, the main thread stack and the system resource, as
    /// in Eden (k_process.cpp, GetUsedUserPhysicalMemorySize).
    fn used_memory(&self) -> u64 {
        self.memory.heap_size()
            + self.memory.physical_memory_size()
            + self.settings.startup_memory
            + self.settings.system_resource_size
    }

    /// The largest heap: the memory that the process can use, less the
    /// code and the main thread stack (the maximum heap size that
    /// KProcess::Run sets in Eden k_process.cpp). An image whose code and
    /// stack are larger than that memory has no room for a heap.
    fn max_heap_size(&self) -> u64 {
        let console = self.settings.console;
        console
            .max_process_memory()
            .saturating_sub(self.settings.startup_memory)
    }

    /// svcSetHeapSize. The size checks are those of Eden
    /// (svc_physical_memory.cpp, SetHeapSize): a multiple of 2 MiB and
    /// less than 8 GiB. Then a heap must be at most `max_heap_size`, and a
    /// larger heap must fit in the application pool (the memory reservation
    /// of Eden k_page_table_base.cpp, SetHeapSize). The memory map checks
    /// the rest.
    fn set_heap_size(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let size = vcpu.reg(Reg::x(1))?;
        if !size.is_multiple_of(HEAP_SIZE_ALIGNMENT) || size >= HEAP_SIZE_LIMIT {
            return reply(vcpu, RESULT_INVALID_SIZE);
        }
        if size > self.max_heap_size() {
            return reply(vcpu, RESULT_OUT_OF_MEMORY);
        }
        let growth = size.saturating_sub(self.memory.heap_size());
        if self.used_memory() + growth > self.settings.console.application_pool_size() {
            return reply(vcpu, RESULT_LIMIT_REACHED);
        }
        let result = self.memory.set_heap_size(size)?;
        if result == RESULT_SUCCESS {
            vcpu.set_reg(Reg::x(1), HEAP_REGION.start)?;
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        reply(vcpu, result)
    }

    /// svcArbitrateLock: if the lock at `address` still holds the handle of
    /// its owner with the wait bit, the thread waits until the owner gives
    /// it the lock (Eden k_condition_variable.cpp, WaitForAddress).
    /// Otherwise the lock changed, and the call succeeds at once. Smac does
    /// not raise the priority of the owner.
    fn arbitrate_lock(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let owner_handle = vcpu.reg(Reg::x(0))? as u32;
        let address = vcpu.reg(Reg::x(1))?;
        let tag = vcpu.reg(Reg::x(2))? as u32;
        if let Some(result) = check_lock_address(address) {
            return continue_with(vcpu, result);
        }
        let Some(value) = self.read_u32(address) else {
            return continue_with(vcpu, RESULT_INVALID_CURRENT_MEMORY);
        };
        if value != owner_handle | HANDLE_WAIT_MASK {
            return continue_with(vcpu, RESULT_SUCCESS);
        }
        // The owner is a handle of the table: not a pseudo-handle.
        let Some(owner) = self.handles.thread(owner_handle) else {
            return continue_with(vcpu, RESULT_INVALID_HANDLE);
        };
        let id = self.switch_out(vcpu, core, State::Waiting)?;
        self.begin_wait(id, None, None);
        self.threads.get_mut(&id).unwrap().arbitration = Some(Arbitration::Lock {
            address,
            tag,
            owner,
        });
        Ok(Next::Switch)
    }

    /// svcArbitrateUnlock: the thread gives the lock at `address` to the
    /// waiter of the highest priority (Eden SignalToAddress).
    fn arbitrate_unlock(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        if let Some(result) = check_lock_address(address) {
            return reply(vcpu, result);
        }
        let owner = self.scheduler.running(core).unwrap();
        let (next, value) = self.take_lock_waiter(owner, address);
        let result = match self.write_u32(address, value) {
            true => RESULT_SUCCESS,
            false => RESULT_INVALID_CURRENT_MEMORY,
        };
        if let Some(next) = next {
            self.end_arbitration(next, result);
        }
        reply(vcpu, result)
    }

    /// svcWaitProcessWideKeyAtomic: the thread gives the lock at `address`
    /// to its next waiter, marks the condition variable `key` (1: it has a
    /// waiter), and waits for a signal of `key`, then for the lock (Eden
    /// KConditionVariable::Wait). A timeout of zero does not wait: TimedOut.
    /// After a timeout, the thread does not hold the lock.
    fn wait_process_wide_key_atomic(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        core: usize,
    ) -> Result<Next, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        // Eden aligns the key down to 4 bytes (svc_condition_variable.cpp).
        let key = vcpu.reg(Reg::x(1))? & !3;
        let tag = vcpu.reg(Reg::x(2))? as u32;
        let timeout = vcpu.reg(Reg::x(3))? as i64;
        if let Some(result) = check_lock_address(address) {
            return continue_with(vcpu, result);
        }
        let owner = self.scheduler.running(core).unwrap();
        let (next, value) = self.take_lock_waiter(owner, address);
        if let Some(next) = next {
            self.end_arbitration(next, RESULT_SUCCESS);
        }
        // Eden does not check this write.
        self.write_u32(key, 1);
        if !self.write_u32(address, value) {
            return continue_with(vcpu, RESULT_INVALID_CURRENT_MEMORY);
        }
        if timeout == 0 {
            return continue_with(vcpu, RESULT_TIMED_OUT);
        }
        let deadline = (timeout > 0).then(|| Instant::now() + Duration::from_nanos(timeout as u64));
        let id = self.switch_out(vcpu, core, State::Waiting)?;
        self.begin_wait(id, None, deadline);
        self.threads.get_mut(&id).unwrap().arbitration =
            Some(Arbitration::ConditionVariable { key, address, tag });
        Ok(Next::Switch)
    }

    /// svcWaitForAddress, with the checks of Eden in their order
    /// (svc_address_arbiter.cpp, WaitForAddress; k_address_arbiter.cpp,
    /// WaitIfEqual): InvalidCurrentMemory for a kernel address,
    /// InvalidAddress for an address that is not 4-byte aligned and
    /// InvalidEnumValue for an unknown ArbitrationType. For WaitIfEqual, the
    /// u32 at the address must be the value (else InvalidState) and the
    /// timeout must not be 0 (else TimedOut); then the thread waits for a
    /// signal to the address. WaitIfLessThan and
    /// DecrementAndWaitIfLessThan give an error that names them.
    fn wait_for_address(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let kind = vcpu.reg(Reg::x(1))? as u32;
        let value = vcpu.reg(Reg::x(2))?;
        let timeout = vcpu.reg(Reg::x(3))? as i64;
        if let Some(result) = check_lock_address(address) {
            return continue_with(vcpu, result);
        }
        let wide = kind == ARBITRATION_WAIT_IF_EQUAL_64;
        if wide && !address.is_multiple_of(8) {
            return continue_with(vcpu, RESULT_INVALID_ADDRESS);
        }
        if kind != ARBITRATION_WAIT_IF_EQUAL && !wide {
            let name = UNIMPLEMENTED_ARBITRATION_TYPES
                .iter()
                .find(|&&(number, _)| number == kind);
            let Some((_, name)) = name else {
                return continue_with(vcpu, RESULT_INVALID_ENUM_VALUE);
            };
            return Err(Error::Unimplemented(format!(
                "svcWaitForAddress of the ArbitrationType {kind} ({name})"
            )));
        }
        let current = if wide {
            // An aligned 8-byte read of one page.
            let mut bytes = [0; 8];
            self.memory
                .read(address, &mut bytes)
                .ok()
                .map(|()| u64::from_le_bytes(bytes))
        } else {
            self.read_u32(address).map(u64::from)
        };
        let Some(current) = current else {
            return continue_with(vcpu, RESULT_INVALID_CURRENT_MEMORY);
        };
        let value = if wide { value } else { value & 0xffff_ffff };
        if current != value {
            return continue_with(vcpu, RESULT_INVALID_STATE);
        }
        if timeout == 0 {
            return continue_with(vcpu, RESULT_TIMED_OUT);
        }
        let deadline = (timeout > 0).then(|| Instant::now() + Duration::from_nanos(timeout as u64));
        let id = self.switch_out(vcpu, core, State::Waiting)?;
        self.begin_wait(id, None, deadline);
        self.threads.get_mut(&id).unwrap().arbitration = Some(Arbitration::Address { address });
        Ok(Next::Switch)
    }

    /// svcSignalToAddress, with the checks of svcWaitForAddress, then
    /// InvalidEnumValue for an unknown SignalType (Eden
    /// svc_address_arbiter.cpp). It wakes up to `count` threads that wait
    /// for the address, in the order of their priorities, then of their
    /// waits; all of them if `count` is not positive (Eden
    /// k_address_arbiter.cpp, Signal). SignalAndIncrementIfEqual first
    /// changes the u32 at the address from the value to the value plus 1,
    /// in one atomic step: InvalidCurrentMemory if it cannot, and
    /// InvalidState if the u32 is not the value, with no thread woken.
    /// SignalAndModifyByWaitingCountIfEqual changes it in the same way to a
    /// value that depends on the waiting threads (Eden k_address_arbiter.cpp,
    /// SignalAndModifyByWaitingCountIfEqual).
    fn signal_to_address(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Next, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let kind = vcpu.reg(Reg::x(1))? as u32;
        let value = vcpu.reg(Reg::x(2))? as u32;
        let count = vcpu.reg(Reg::x(3))? as u32 as i32;
        if let Some(result) = check_lock_address(address) {
            return continue_with(vcpu, result);
        }
        let mut waiters = self.arbitration_waiters(|arbitration| {
            matches!(arbitration, Arbitration::Address { address: waits } if waits == address)
        });
        // The new value of the u32 at the address, if the type changes it
        // (Eden k_address_arbiter.cpp, SignalAndIncrementIfEqual and
        // SignalAndModifyByWaitingCountIfEqual): the value plus 1 with no
        // waiter; with waiters, the value minus 2 for a count that is not
        // positive, minus 1 if all of them wake, and the value itself if
        // some stay.
        let new_value = match kind {
            SIGNAL => None,
            SIGNAL_AND_INCREMENT_IF_EQUAL => Some(value.wrapping_add(1)),
            SIGNAL_AND_MODIFY_BY_WAITING_COUNT_IF_EQUAL => {
                Some(modified_by_waiting_count(value, count, waiters.len()))
            }
            _ => return continue_with(vcpu, RESULT_INVALID_ENUM_VALUE),
        };
        if let Some(new_value) = new_value {
            // The new value replaces the u32 if the u32 is the value. Eden
            // only reads the u32 when the new value equals the value; Smac
            // writes the same value back.
            let update = &mut |old: u32| if old == value { new_value } else { old };
            match self.memory.update_u32(address, update) {
                Ok(old) if old == value => {}
                Ok(_) => return continue_with(vcpu, RESULT_INVALID_STATE),
                Err(Error::InvalidUserWrite { .. }) => {
                    return continue_with(vcpu, RESULT_INVALID_CURRENT_MEMORY);
                }
                Err(error) => return Err(error),
            }
        }
        if count > 0 {
            waiters.truncate(count as usize);
        }
        for id in waiters {
            self.end_arbitration(id, RESULT_SUCCESS);
        }
        continue_with(vcpu, RESULT_SUCCESS)
    }

    /// svcSignalProcessWideKey: wakes up to `count` threads that wait for
    /// the condition variable `key`, in the order of their priorities, then
    /// of their waits. Each one takes its lock if the lock is free, or
    /// waits for its owner (Eden KConditionVariable::Signal and
    /// SignalImpl). The key becomes 0 when no thread waits for it.
    fn signal_process_wide_key(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let key = vcpu.reg(Reg::x(0))? & !3;
        let count = vcpu.reg(Reg::x(1))? as u32 as i32;
        let mut waiters = self.arbitration_waiters(|arbitration| {
            matches!(arbitration, Arbitration::ConditionVariable { key: waits, .. } if waits == key)
        });
        let woken = match count {
            1.. => waiters.len().min(count as usize),
            _ => waiters.len(),
        };
        let rest = waiters.split_off(woken);
        for id in waiters {
            self.take_lock_after_signal(id);
        }
        if rest.is_empty() {
            self.write_u32(key, 0);
        }
        Ok(Control::Continue)
    }

    /// A thread that a condition variable signaled takes its lock, as Eden
    /// SignalImpl does: a free lock (0) gets the tag of the thread, which
    /// stops waiting. A held lock gets the wait bit, and the thread waits
    /// for its owner. A lock whose owner is not a thread ends the wait with
    /// InvalidState.
    fn take_lock_after_signal(&mut self, id: ThreadId) {
        let Some(Arbitration::ConditionVariable { address, tag, .. }) =
            self.threads.get_mut(&id).unwrap().arbitration.take()
        else {
            unreachable!("the thread waits for a condition variable");
        };
        let old = self
            .memory
            .update_u32(address, &mut |old| match old {
                0 => tag,
                old => old | HANDLE_WAIT_MASK,
            })
            .ok();
        match old {
            None => self.end_arbitration(id, RESULT_INVALID_CURRENT_MEMORY),
            Some(0) => self.end_arbitration(id, RESULT_SUCCESS),
            Some(old) => match self.handles.thread(old & !HANDLE_WAIT_MASK) {
                Some(owner) => {
                    // The thread joins the waiters of the lock now, behind
                    // those of its priority, as in Eden
                    // (LockWithPriorityInheritanceComparator).
                    let thread = self.threads.get_mut(&id).unwrap();
                    thread.arbitration = Some(Arbitration::Lock {
                        address,
                        tag,
                        owner,
                    });
                    thread.wait_order = self.next_wait;
                    self.next_wait += 1;
                }
                None => self.end_arbitration(id, RESULT_INVALID_STATE),
            },
        }
    }

    /// Takes the waiter of the highest priority off the lock at `address`
    /// that `owner` holds, and gives it the other waiters of the lock, as
    /// Eden KThread::RemoveWaiterByKey. Gives the waiter and the new value
    /// of the lock: its tag, with the wait bit if other threads wait, or 0
    /// if no thread waits.
    fn take_lock_waiter(&mut self, owner: ThreadId, address: u64) -> (Option<ThreadId>, u32) {
        let waiters = self.arbitration_waiters(|arbitration| {
            matches!(arbitration, Arbitration::Lock { address: lock, owner: holder, .. }
                if lock == address && holder == owner)
        });
        let Some(&next) = waiters.first() else {
            return (None, 0);
        };
        for &waiter in &waiters[1..] {
            if let Some(Arbitration::Lock { owner, .. }) =
                &mut self.threads.get_mut(&waiter).unwrap().arbitration
            {
                *owner = next;
            }
        }
        let Some(Arbitration::Lock { tag, .. }) = self.threads[&next].arbitration else {
            unreachable!("the waiter waits for a lock");
        };
        let wait_bit = if waiters.len() > 1 {
            HANDLE_WAIT_MASK
        } else {
            0
        };
        (Some(next), tag | wait_bit)
    }

    /// The threads whose arbitration matches `filter`, in the order of
    /// their priorities, then of their waits.
    fn arbitration_waiters(&self, filter: impl Fn(Arbitration) -> bool) -> Vec<ThreadId> {
        let mut waiters: Vec<(u8, u64, ThreadId)> = self
            .threads
            .iter()
            .filter(|(_, thread)| thread.arbitration.is_some_and(&filter))
            .map(|(&id, thread)| (self.scheduler.priority(id).unwrap(), thread.wait_order, id))
            .collect();
        waiters.sort();
        waiters.into_iter().map(|(_, _, id)| id).collect()
    }

    /// Ends the arbitration wait of thread `id` with `result`.
    fn end_arbitration(&mut self, id: ThreadId, result: u32) {
        let thread = self.threads.get_mut(&id).unwrap();
        thread.arbitration = None;
        thread.deadline = None;
        thread.context.as_mut().unwrap().x[0] = result.into();
        self.make_runnable(id);
    }

    /// The u32 at `va` with one atomic load, if EL0 can read it.
    fn read_u32(&self, va: u64) -> Option<u32> {
        self.memory.load_u32(va).ok()
    }

    /// Writes `value` to the u32 at `va` in one atomic store. False if EL0
    /// cannot write it.
    fn write_u32(&self, va: u64, value: u32) -> bool {
        self.memory.update_u32(va, &mut |_| value).is_ok()
    }

    /// svcBreak. A break that only notifies a debugger succeeds: Smac has
    /// no debugger. Another break stops the run with `Error::Break`, with
    /// the first `BREAK_DATA_LIMIT` bytes of its data, as Eden logs them
    /// (svc_exception.cpp, Break). Data that EL0 cannot read is left out.
    fn break_(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let reason = vcpu.reg(Reg::x(0))? as u32;
        if reason & BREAK_NOTIFICATION_ONLY != 0 {
            return reply(vcpu, RESULT_SUCCESS);
        }
        let address = vcpu.reg(Reg::x(1))?;
        let size = vcpu.reg(Reg::x(2))?.min(BREAK_DATA_LIMIT);
        let data = read_user_bytes(&self.memory, address, size).unwrap_or_default();
        let svc = vcpu.sys_reg(SysReg::ELR_EL1)?.wrapping_sub(4);
        let places = self.stop_site(vcpu, svc)?;
        Err(Error::Break {
            reason,
            data,
            places,
        })
    }

    /// The places of the thread that stopped at the instruction `at`, by
    /// `Modules::describe`: `at`, the call that X30 returns to, then the
    /// call of each
    /// frame record of the chain from X29 (a frame record is the old X29
    /// and X30: AAPCS64, Procedure Call Standard for the Arm 64-bit
    /// Architecture). A call is 4 bytes before its return address. X30 is
    /// left out when the first record holds it: the function saved it
    /// there. The chain ends at `FRAME_LIMIT` return addresses, or at a
    /// frame pointer that is 0, not aligned to 8, not above the last one,
    /// or that EL0 cannot read.
    fn stop_site(&self, vcpu: &Vcpu<'_>, at: u64) -> Result<Vec<String>, Error> {
        Ok(self.places(at, vcpu.reg(Reg::x(30))?, vcpu.reg(Reg::x(29))?))
    }

    /// The places of `stop_site` for the instruction `at`, the link
    /// register `link` and the frame pointer `frame`.
    fn places(&self, at: u64, link: u64, mut frame: u64) -> Vec<String> {
        let mut returns = vec![link];
        while returns.len() < FRAME_LIMIT && frame != 0 && frame.is_multiple_of(8) {
            let Ok(record) = read_user_bytes(&self.memory, frame, 16) else {
                break;
            };
            let next = u64::from_le_bytes(record[..8].try_into().unwrap());
            returns.push(u64::from_le_bytes(record[8..].try_into().unwrap()));
            if next <= frame {
                break;
            }
            frame = next;
        }
        if returns.get(1) == Some(&link) {
            returns.remove(0);
        }
        let calls = returns
            .into_iter()
            .filter(|&address| address != 0)
            .map(|address| address.wrapping_sub(4));
        std::iter::once(at)
            .chain(calls)
            .map(|address| self.modules.describe(address))
            .collect()
    }

    /// A report of each thread, for debugging a program that stops making
    /// progress: its ID, state, priority and core, what it waits for (the
    /// handles of svcWaitSynchronization with the service and command that
    /// made each event, the lock, condition variable or address, and the
    /// deadline), and the places of its saved context, as `stop_site`
    /// gives them. A thread that a core runs has no saved context.
    pub fn thread_report(&self) -> Vec<String> {
        let now = Instant::now();
        let graphics = self.applet.graphics();
        let mut lines = graphics.channels.report();
        lines.extend(graphics.channels.qmd_report());
        lines.extend(graphics.syncpoints.report());
        for (&id, thread) in &self.threads {
            let state = self.scheduler.state(id);
            let mut line = format!(
                "thread {} {state:?} priority {:?} core {:?}",
                id.0,
                self.scheduler.priority(id),
                self.scheduler.core(id)
            );
            if let Some(waits) = &thread.waits_for {
                let objects: Vec<String> = waits
                    .iter()
                    .map(|waitable| match waitable {
                        Waitable::Thread(thread) => format!("thread {}", thread.0),
                        Waitable::Event(event) => format!(
                            "event {} ({}, {})",
                            event.0,
                            self.events.label(*event).unwrap_or("kernel"),
                            if self.events.is_signaled(*event) {
                                "signaled"
                            } else {
                                "clear"
                            }
                        ),
                    })
                    .collect();
                line += &format!(", waits for [{}]", objects.join(", "));
            }
            if let Some(arbitration) = &thread.arbitration {
                line += &format!(", arbitration {arbitration:x?}");
            }
            if let Some(deadline) = thread.deadline {
                line += &format!(", wakes in {:?}", deadline.saturating_duration_since(now));
            }
            if let Some(context) = &thread.context {
                line += &format!(
                    "; at {}",
                    self.places(context.pc, context.x[30], context.x[29])
                        .join(" <- ")
                );
            }
            lines.push(line);
        }
        lines
    }

    /// The places of the thread at a guest exception: the instruction at
    /// ELR_EL1, which took it, and the calls of `stop_site`.
    pub fn exception_site(&self, vcpu: &Vcpu<'_>) -> Result<Vec<String>, Error> {
        self.stop_site(vcpu, vcpu.sys_reg(SysReg::ELR_EL1)?)
    }

    /// Gives the reports of the kernel the modules of the process.
    pub fn set_modules(&mut self, modules: Modules) {
        self.modules = modules;
    }

    /// svcMapPhysicalMemory, with the checks of Eden in their order
    /// (svc_physical_memory.cpp, MapPhysicalMemory): an aligned address
    /// (InvalidAddress), an aligned size that is not zero (InvalidSize), a
    /// range that does not wrap (InvalidMemoryRegion), and a process with a
    /// system resource (InvalidState). The memory map checks the region,
    /// and the new memory must fit in the application pool (the memory
    /// reservation of Eden k_page_table_base.cpp, MapPhysicalMemory).
    fn map_physical_memory(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let result = if !address.is_multiple_of(mmu::GRANULE) {
            RESULT_INVALID_ADDRESS
        } else if !size.is_multiple_of(mmu::GRANULE) || size == 0 {
            RESULT_INVALID_SIZE
        } else if address.checked_add(size).is_none() {
            RESULT_INVALID_MEMORY_REGION
        } else if self.settings.system_resource_size == 0 {
            RESULT_INVALID_STATE
        } else {
            let pool = self.settings.console.application_pool_size();
            let available = pool.saturating_sub(self.used_memory());
            self.memory.map_physical_memory(address, size, available)?
        };
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        reply(vcpu, result)
    }

    /// svcUnmapPhysicalMemory, with the checks of svcMapPhysicalMemory in
    /// their order (Eden svc_physical_memory.cpp, UnmapPhysicalMemory),
    /// then those of the memory map.
    fn unmap_physical_memory(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let result = if !address.is_multiple_of(mmu::GRANULE) {
            RESULT_INVALID_ADDRESS
        } else if !size.is_multiple_of(mmu::GRANULE) || size == 0 {
            RESULT_INVALID_SIZE
        } else if address.checked_add(size).is_none() {
            RESULT_INVALID_MEMORY_REGION
        } else if self.settings.system_resource_size == 0 {
            RESULT_INVALID_STATE
        } else {
            self.memory.unmap_physical_memory(address, size)?
        };
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        reply(vcpu, result)
    }

    fn set_memory_attribute(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let mask = vcpu.reg(Reg::x(2))? as u32;
        let value = vcpu.reg(Reg::x(3))? as u32;
        let result = self.memory.set_attribute(address, size, mask, value)?;
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    fn set_gpu_memory_attribute(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let mask = vcpu.reg(Reg::x(2))? as u32;
        let value = vcpu.reg(Reg::x(3))? as u32;
        let result = self.memory.set_gpu_attribute(address, size, mask, value)?;
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    fn map_or_unmap_memory(&mut self, vcpu: &mut Vcpu<'_>, map: bool) -> Result<Control, Error> {
        let dst = vcpu.reg(Reg::x(0))?;
        let src = vcpu.reg(Reg::x(1))?;
        let size = vcpu.reg(Reg::x(2))?;
        let result = if map {
            self.memory.map_memory(dst, src, size)?
        } else {
            self.memory.unmap_memory(dst, src, size)?
        };
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// svcCreateTransferMemory, with the checks of Eden in their order
    /// (svc/svc_transfer_memory.cpp, CreateTransferMemory; KTransferMemory):
    /// address and size alignment, wrap, a permission of none, read or read
    /// and write, then the lock of the memory, then the handle.
    fn create_transfer_memory(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(1))?;
        let size = vcpu.reg(Reg::x(2))?;
        let permission = Permission(vcpu.reg(Reg::x(3))? as u32);
        let (result, handle) = if !address.is_multiple_of(mmu::GRANULE) {
            (RESULT_INVALID_ADDRESS, 0)
        } else if !size.is_multiple_of(mmu::GRANULE) || size == 0 {
            (RESULT_INVALID_SIZE, 0)
        } else if address.checked_add(size).is_none() {
            (RESULT_INVALID_CURRENT_MEMORY, 0)
        } else if !matches!(
            // IsValidTransferMemoryPermission.
            permission,
            Permission::NONE | Permission::READ | Permission::READ_WRITE
        ) {
            (RESULT_INVALID_NEW_MEMORY_PERMISSION, 0)
        } else {
            match self
                .memory
                .lock_transfer_memory(address, size, permission)?
            {
                RESULT_SUCCESS => {
                    let memory = Object::TransferMemory {
                        address,
                        size,
                        kept: false,
                    };
                    match self.handles.add(memory) {
                        Some(handle) => (RESULT_SUCCESS, handle),
                        None => {
                            self.memory.unlock_transfer_memory(address, size)?;
                            (RESULT_HANDLE_TABLE_FULL, 0)
                        }
                    }
                }
                result => (result, 0),
            }
        };
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        vcpu.set_reg(Reg::x(0), result.into())?;
        vcpu.set_reg(Reg::x(1), handle.into())?;
        Ok(Control::Continue)
    }

    /// svcMapSharedMemory or svcUnmapSharedMemory, with the checks of Eden
    /// in their order (svc/svc_shared_memory.cpp; k_shared_memory.cpp, Map
    /// and Unmap): address and size alignment, wrap, a read or read-write
    /// permission, the handle, the region of shared memory, the size of the
    /// object and its permission. The memory checks the pages.
    fn map_or_unmap_shared_memory(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        map: bool,
    ) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let address = vcpu.reg(Reg::x(1))?;
        let size = vcpu.reg(Reg::x(2))?;
        let permission = Permission(vcpu.reg(Reg::x(3))? as u32);
        let result = (|| {
            if !address.is_multiple_of(mmu::GRANULE) {
                return Ok(RESULT_INVALID_ADDRESS);
            }
            if !size.is_multiple_of(mmu::GRANULE) || size == 0 {
                return Ok(RESULT_INVALID_SIZE);
            }
            let Some(end) = address.checked_add(size) else {
                return Ok(RESULT_INVALID_CURRENT_MEMORY);
            };
            // Read or read and write (IsValidSharedMemoryPermission).
            if map && !matches!(permission, Permission::READ | Permission::READ_WRITE) {
                return Ok(RESULT_INVALID_NEW_MEMORY_PERMISSION);
            }
            let Some(shared) = self.handles.shared_memory(handle) else {
                return Ok(RESULT_INVALID_HANDLE);
            };
            if !Regions::PROCESS.can_contain_shared(address, end) {
                return Ok(RESULT_INVALID_MEMORY_REGION);
            }
            if size != shared.size {
                return Ok(RESULT_INVALID_SIZE);
            }
            if map {
                if permission != shared.permission {
                    return Ok(RESULT_INVALID_NEW_MEMORY_PERMISSION);
                }
                self.memory
                    .map_shared_memory(shared.id, address, size, permission)
            } else {
                self.memory.unmap_shared_memory(shared.id, address, size)
            }
        })()?;
        if result == RESULT_SUCCESS {
            // The page tables changed: return through the TLB flush stub.
            vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
        }
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    fn query_memory(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let info_address = vcpu.reg(Reg::x(0))?;
        let address = vcpu.reg(Reg::x(2))?;
        let info = self.memory.query(address);
        self.memory.write(info_address, &info.bytes())?;
        vcpu.set_reg(Reg::x(0), RESULT_SUCCESS.into())?;
        vcpu.set_reg(Reg::x(1), PAGE_INFO)?;
        Ok(Control::Continue)
    }

    fn get_info(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let info_type = vcpu.reg(Reg::x(1))? as u32;
        let handle = vcpu.reg(Reg::x(2))? as u32;
        let sub_type = vcpu.reg(Reg::x(3))?;
        if info_type == INFO_TYPE_RANDOM_ENTROPY {
            return self.random_entropy(vcpu, handle, sub_type);
        }
        let info = match info_type {
            INFO_TYPE_CORE_MASK => Some(self.settings.core_mask),
            INFO_TYPE_PRIORITY_MASK => Some(self.settings.priority_mask),
            INFO_TYPE_TOTAL_MEMORY_SIZE => Some(self.settings.console.total_memory()),
            // The system resource of the NPDM, as in Eden (k_process.h,
            // GetTotalSystemResourceSize). The kernel of Smac keeps its
            // page tables and its other data in host memory, so it uses
            // none of the resource.
            INFO_TYPE_SYSTEM_RESOURCE_SIZE_TOTAL => Some(self.settings.system_resource_size),
            INFO_TYPE_SYSTEM_RESOURCE_SIZE_USED => Some(0),
            INFO_TYPE_USED_MEMORY_SIZE => Some(self.used_memory()),
            INFO_TYPE_USER_EXCEPTION_CONTEXT_ADDRESS => Some(THREAD_LOCAL_AREA.start),
            // Eden (k_process.cpp, GetTotalNonSystemUserPhysicalMemorySize
            // and GetUsedNonSystemUserPhysicalMemorySize) takes the system
            // resource away from both.
            INFO_TYPE_TOTAL_NON_SYSTEM_MEMORY_SIZE => Some(
                self.settings
                    .console
                    .total_memory()
                    .saturating_sub(self.settings.system_resource_size),
            ),
            INFO_TYPE_USED_NON_SYSTEM_MEMORY_SIZE => {
                Some(self.used_memory() - self.settings.system_resource_size)
            }
            _ => process_info(info_type),
        };
        let Some(info) = info else {
            return Err(Error::Unimplemented(format!(
                "svcGetInfo info type {info_type}"
            )));
        };
        // The checks of Ryujinx (Syscall.cs, GetInfo): the sub-type, then
        // the handle.
        if sub_type != 0 {
            vcpu.set_reg(Reg::x(0), RESULT_INVALID_COMBINATION.into())?;
            return Ok(Control::Continue);
        }
        // The handle table has no process objects, so the current process
        // pseudo-handle is the only process handle. Ryujinx gives
        // InvalidHandle for a handle that is not a process.
        if handle != CURRENT_PROCESS_HANDLE {
            vcpu.set_reg(Reg::x(0), RESULT_INVALID_HANDLE.into())?;
            return Ok(Control::Continue);
        }
        vcpu.set_reg(Reg::x(0), RESULT_SUCCESS.into())?;
        vcpu.set_reg(Reg::x(1), info)?;
        Ok(Control::Continue)
    }

    /// A sleep makes the thread wait until its deadline. A yield puts the
    /// thread behind the runnable threads of its priority on its core.
    fn sleep_thread(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let nanoseconds = vcpu.reg(Reg::x(0))? as i64;
        let (state, deadline) = match nanoseconds {
            1.. => {
                let deadline = Instant::now() + Duration::from_nanos(nanoseconds as u64);
                (State::Waiting, Some(deadline))
            }
            -2..=0 => (State::Runnable, None),
            _ => {
                return Err(Error::Unsupported(format!(
                    "svcSleepThread with {nanoseconds} ns"
                )));
            }
        };
        let id = self.switch_out(vcpu, core, state)?;
        self.begin_wait(id, None, deadline);
        Ok(Next::Switch)
    }

    /// Creates a thread that is not started. The checks and their order are
    /// those of Eden (svc_thread.cpp, CreateThread): a core of the core
    /// mask of the process (InvalidCoreId), then a priority of its priority
    /// mask (InvalidPriority).
    fn create_thread(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let entry = vcpu.reg(Reg::x(1))?;
        let argument = vcpu.reg(Reg::x(2))?;
        let stack_top = vcpu.reg(Reg::x(3))?;
        let priority = vcpu.reg(Reg::x(4))? as u32;
        let core = match vcpu.reg(Reg::x(5))? as u32 as i32 {
            DEFAULT_PROCESSOR => self.settings.main_thread_core,
            core => core as u32 as usize,
        };
        if core >= CORE_COUNT || self.settings.core_mask & 1 << core == 0 {
            return reply(vcpu, RESULT_INVALID_CPU_CORE);
        }
        if priority > u32::from(LOWEST_PRIORITY) || self.settings.priority_mask & 1 << priority == 0
        {
            return reply(vcpu, RESULT_INVALID_PRIORITY);
        }
        let tls = self.free_tls()?;
        let id = ThreadId(self.next_thread);
        let Some(handle) = self.handles.add(Object::Thread(id)) else {
            return reply(vcpu, RESULT_HANDLE_TABLE_FULL);
        };
        self.next_thread += 1;
        // A new thread gets a zeroed thread-local region (Ryujinx
        // KThread.Initialize), with its handle (Eden svc_thread.cpp,
        // CreateThread).
        let mut region = [0; TLS_SIZE as usize];
        let handle_at = TLS_THREAD_HANDLE_OFFSET as usize;
        region[handle_at..handle_at + 4].copy_from_slice(&handle.to_le_bytes());
        self.memory.write(tls, &region)?;
        let thread = Thread {
            context: Some(ThreadContext::new(entry, argument, stack_top, tls)),
            deadline: None,
            waits_for: None,
            arbitration: None,
            wait_order: 0,
            tls,
            handles: 1,
            wait_cancelled: false,
            restarts: false,
        };
        self.threads.insert(id, thread);
        self.scheduler.add(id, priority as u8, core);
        vcpu.set_reg(Reg::x(1), handle.into())?;
        reply(vcpu, RESULT_SUCCESS)
    }

    /// A thread-local region that no thread has. The first region is
    /// reserved.
    fn free_tls(&self) -> Result<u64, Error> {
        let count = THREAD_LOCAL_AREA.size / TLS_SIZE;
        (1..count)
            .map(|slot| THREAD_LOCAL_AREA.start + slot * TLS_SIZE)
            .find(|&tls| self.threads.values().all(|thread| thread.tls != tls))
            .ok_or_else(|| Error::Unsupported(format!("more than {} threads", count - 1)))
    }

    /// Makes a created thread runnable. As in Ryujinx (KThread.Start), an
    /// exited thread gives ThreadTerminating, and a thread that runs or
    /// waits gives InvalidState.
    fn start_thread(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let Some(id) = self.thread_of(handle, core) else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        let result = match self.scheduler.state(id) {
            Some(State::Created) => {
                self.make_runnable(id);
                RESULT_SUCCESS
            }
            Some(State::Exited) => RESULT_THREAD_TERMINATING,
            _ => RESULT_INVALID_STATE,
        };
        reply(vcpu, result)
    }

    /// The priority of a thread. Ryujinx (Syscall.cs, GetThreadPriority)
    /// gives InvalidHandle for a handle that is not a thread.
    fn get_thread_priority(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(1))? as u32;
        let Some(priority) = self
            .thread_of(handle, core)
            .and_then(|id| self.scheduler.priority(id))
        else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        vcpu.set_reg(Reg::x(1), priority.into())?;
        reply(vcpu, RESULT_SUCCESS)
    }

    /// svcSetThreadPriority, with the checks of Eden in their order
    /// (svc_thread.cpp, SetThreadPriority): a priority of 0 to 0x3f and of
    /// the priority mask (InvalidPriority), then a thread handle
    /// (InvalidHandle). The thread can then preempt the thread of its core,
    /// or the thread of a higher priority on its core can preempt it.
    /// Smac has no priority inheritance, so the base priority is the
    /// priority.
    fn set_thread_priority(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let priority = vcpu.reg(Reg::x(1))? as u32;
        if priority > u32::from(LOWEST_PRIORITY) || self.settings.priority_mask & 1 << priority == 0
        {
            return reply(vcpu, RESULT_INVALID_PRIORITY);
        }
        let Some(id) = self.thread_of(handle, core) else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        self.scheduler.set_priority(id, priority as u8);
        let home = self.scheduler.core(id).unwrap();
        self.wake_core(home);
        reply(vcpu, RESULT_SUCCESS)
    }

    /// The ID of a thread: its `ThreadId`, which is unique in the process.
    /// Ryujinx (Syscall.cs, GetThreadId) gives InvalidHandle for a handle
    /// that is not a thread.
    fn get_thread_id(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(1))? as u32;
        let Some(id) = self.thread_of(handle, core) else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        vcpu.set_reg(Reg::x(1), id.0)?;
        reply(vcpu, RESULT_SUCCESS)
    }

    /// svcSetThreadCoreMask, with the checks of Eden in their order
    /// (svc_thread.cpp, SetThreadCoreMask, and k_thread.cpp,
    /// KThread::SetCoreMask). A thread of Smac runs only on one core, so
    /// the call moves the thread to its new ideal core. With no ideal core
    /// (-1), the thread stays on its core if the mask has it, else it
    /// moves to the highest core of the mask, as in Eden; Horizon can move
    /// such a thread between the cores of the mask later. The affinity
    /// mask is checked, and Smac does not keep it.
    /// svcGetThreadCoreMask: W2 is a thread handle. W1 returns the ideal
    /// core and X2 the affinity mask (Switchbrew SVC; libnx svc.s, where X0
    /// and X1 keep the output pointers; Eden KThread::GetCoreMask).
    fn get_thread_core_mask(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(2))? as u32;
        let Some((ideal, mask)) = self
            .thread_of(handle, core)
            .and_then(|id| self.scheduler.core_mask(id))
        else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        vcpu.set_reg(Reg::x(1), ideal as u32 as u64)?;
        vcpu.set_reg(Reg::x(2), mask)?;
        reply(vcpu, RESULT_SUCCESS)
    }

    fn set_thread_core_mask(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let mut ideal = vcpu.reg(Reg::x(1))? as u32 as i32;
        let mut mask = vcpu.reg(Reg::x(2))?;
        let process_mask = self.settings.core_mask;
        if ideal == DEFAULT_PROCESSOR {
            ideal = self.settings.main_thread_core as i32;
            mask = 1 << ideal;
        } else if mask | process_mask != process_mask {
            return reply(vcpu, RESULT_INVALID_CPU_CORE);
        } else if mask == 0 {
            return reply(vcpu, RESULT_INVALID_COMBINATION);
        } else if (0..64).contains(&ideal) {
            if mask & 1 << ideal == 0 {
                return reply(vcpu, RESULT_INVALID_COMBINATION);
            }
        } else if ideal != IDEAL_CORE_NO_UPDATE && ideal != IDEAL_CORE_DONT_CARE {
            return reply(vcpu, RESULT_INVALID_CPU_CORE);
        }
        let Some(id) = self.thread_of(handle, core) else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        let new_core = match ideal {
            IDEAL_CORE_NO_UPDATE => {
                // Eden KThread::SetCoreMask keeps the ideal core.
                let (kept, _) = self.scheduler.core_mask(id).unwrap();
                if kept < 0 || mask & 1 << kept == 0 {
                    return reply(vcpu, RESULT_INVALID_COMBINATION);
                }
                ideal = kept;
                kept as usize
            }
            IDEAL_CORE_DONT_CARE => {
                let current = self.scheduler.core(id).unwrap();
                if mask & 1 << current != 0 {
                    current
                } else {
                    63 - mask.leading_zeros() as usize
                }
            }
            // The process core mask has only cores of Smac.
            ideal => ideal as usize,
        };
        self.move_thread(id, new_core);
        self.scheduler.set_affinity(id, ideal, mask);
        reply(vcpu, RESULT_SUCCESS)
    }

    /// Makes `core` the core of thread `id`. A runnable thread that moves
    /// can preempt the thread of its new core. A running thread leaves its
    /// core at the next preemption check of that core
    /// (`Scheduler::should_preempt`).
    fn move_thread(&mut self, id: ThreadId, core: usize) {
        let old = self.scheduler.set_core(id, core);
        if old == core {
            return;
        }
        match self.scheduler.state(id) {
            Some(State::Runnable) => self.wake_core(core),
            Some(State::Running) => {
                // After two moves the thread can run on neither core.
                let running = self.scheduler.running_core(id).unwrap();
                self.preempt.push(running);
            }
            _ => {}
        }
    }

    /// After a thread became runnable on `core`: wakes the cores that wait,
    /// and stops the thread of `core` if the new thread has a higher
    /// priority.
    fn wake_core(&mut self, core: usize) {
        self.wakeup = true;
        if self.scheduler.should_preempt(core) {
            self.preempt.push(core);
        }
    }

    /// The thread of `handle` for an SVC from `core`. The pseudo-handle
    /// `CURRENT_THREAD_HANDLE` names the thread that calls, as in Ryujinx
    /// (KHandleTable.GetKThread).
    fn thread_of(&self, handle: u32, core: usize) -> Option<ThreadId> {
        if handle == CURRENT_THREAD_HANDLE {
            return self.scheduler.running(core);
        }
        self.handles.thread(handle)
    }

    /// The thread exits. The process ends when no started thread is alive,
    /// as in yuzu: KThread::Run counts a started thread
    /// (KProcess::IncrementRunningThreadCount), and KThread::Exit ends the
    /// process at the last one (KProcess::DecrementRunningThreadCount).
    fn exit_thread(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let id = self.switch_out(vcpu, core, State::Exited)?;
        self.signal_exit(id);
        let thread = self.threads.get_mut(&id).unwrap();
        let context = thread.context.take();
        if thread.handles == 0 {
            self.free_thread(id);
        }
        if !self.scheduler.has_live_threads() {
            self.exited = true;
            self.exit_context = context;
            return Ok(Next::Stop);
        }
        Ok(Next::Switch)
    }

    /// Wakes the threads that wait for thread `id`: an exited thread
    /// signals (Ryujinx KThread.IsSignaled).
    fn signal_exit(&mut self, id: ThreadId) {
        self.wake_waiters(Waitable::Thread(id));
    }

    /// Wakes the threads that wait for `object`, which signaled. Each one
    /// gets success and the index of its first handle of `object`.
    fn wake_waiters(&mut self, object: Waitable) {
        let mut woken = Vec::new();
        for (&waiter, thread) in &mut self.threads {
            let Some(index) = thread
                .waits_for
                .as_ref()
                .and_then(|objects| objects.iter().position(|&waits| waits == object))
            else {
                continue;
            };
            if !std::mem::take(&mut thread.restarts) {
                let context = thread.context.as_mut().unwrap();
                context.x[0] = RESULT_SUCCESS.into();
                context.x[1] = index as u64;
            }
            thread.waits_for = None;
            thread.deadline = None;
            woken.push((thread.wait_order, waiter));
        }
        woken.sort();
        for (_, waiter) in woken {
            self.make_runnable(waiter);
        }
    }

    /// Waits until one of the objects of the handles signals (a thread that
    /// exits, or an event), or until the timeout. The checks, their order and the timeout rules are those of
    /// Ryujinx (Syscall.cs, WaitSynchronization, and KSynchronization.cs,
    /// WaitFor): a timeout of zero does not wait, and a negative one waits
    /// with no limit. A handle of an object that does not signal, such as a
    /// client session, is invalid.
    fn wait_synchronization(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let address = vcpu.reg(Reg::x(1))?;
        let count = vcpu.reg(Reg::x(2))? as u32;
        let timeout = vcpu.reg(Reg::x(3))? as i64;
        if count > WAIT_HANDLE_LIMIT {
            return continue_with(vcpu, RESULT_MAXIMUM_EXCEEDED);
        }
        let bytes = match read_user_bytes(&self.memory, address, u64::from(count) * 4) {
            Ok(bytes) => bytes,
            Err(Error::InvalidUserAddress { .. }) => {
                return continue_with(vcpu, RESULT_USER_COPY_FAILED);
            }
            Err(error) => return Err(error),
        };
        let mut objects = Vec::new();
        let (handles, _) = bytes.as_chunks::<4>();
        for &handle in handles {
            let handle = u32::from_le_bytes(handle);
            let object = match (
                self.handles.thread(handle),
                self.handles.readable_event(handle),
            ) {
                (Some(id), _) => Waitable::Thread(id),
                (_, Some(id)) => Waitable::Event(id),
                _ => return continue_with(vcpu, RESULT_INVALID_HANDLE),
            };
            objects.push(object);
        }
        let signaled = |object: &Waitable| match *object {
            Waitable::Thread(id) => self.scheduler.state(id) == Some(State::Exited),
            Waitable::Event(id) => self.events.is_signaled(id),
        };
        if let Some(index) = objects.iter().position(signaled) {
            vcpu.set_reg(Reg::x(1), index as u64)?;
            return continue_with(vcpu, RESULT_SUCCESS);
        }
        // After a timeout, W1 keeps its value: the Switchbrew SVC page says
        // that the handle index is not updated.
        if timeout == 0 {
            return continue_with(vcpu, RESULT_TIMED_OUT);
        }
        // A cancel that came before the wait, as in Eden
        // (k_synchronization_object.cpp, KSynchronizationObject::Wait).
        if let Some(thread) = self
            .scheduler
            .running(core)
            .and_then(|id| self.threads.get_mut(&id))
            && std::mem::take(&mut thread.wait_cancelled)
        {
            return continue_with(vcpu, RESULT_CANCELLED);
        }
        let deadline = (timeout > 0).then(|| Instant::now() + Duration::from_nanos(timeout as u64));
        let id = self.switch_out(vcpu, core, State::Waiting)?;
        self.begin_wait(id, Some(objects), deadline);
        Ok(Next::Switch)
    }

    /// svcCancelSynchronization: the thread of the handle in W0 (or the
    /// thread that calls, for `CURRENT_THREAD_HANDLE`) stops its wait in
    /// svcWaitSynchronization with Cancelled; a thread that does not wait
    /// there gives Cancelled at its next one. Another handle gives
    /// InvalidHandle (Eden svc_synchronization.cpp, CancelSynchronization;
    /// k_thread.cpp, KThread::WaitCancel).
    fn cancel_synchronization(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        core: usize,
    ) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let Some(id) = self.thread_of(handle, core) else {
            return reply(vcpu, RESULT_INVALID_HANDLE);
        };
        let thread = self.threads.get_mut(&id).unwrap();
        if thread.waits_for.take().is_some() {
            thread.deadline = None;
            thread.context.as_mut().unwrap().x[0] = RESULT_CANCELLED.into();
            self.make_runnable(id);
        } else {
            thread.wait_cancelled = true;
        }
        reply(vcpu, RESULT_SUCCESS)
    }

    /// svcSignalEvent: signals the writable event of the handle in W0, and
    /// wakes the threads that wait for it. As in Eden (svc_event.cpp,
    /// SignalEvent), another handle gives InvalidHandle.
    fn signal_event(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let result = match self.handles.writable_event(handle) {
            None => RESULT_INVALID_HANDLE,
            Some(id) => {
                self.events.signal(id);
                for event in self.events.take_newly_signaled() {
                    self.wake_waiters(Waitable::Event(event));
                }
                RESULT_SUCCESS
            }
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// svcClearEvent: clears the event of the writable or the readable
    /// handle in W0, whether it is signaled or not. As in Eden
    /// (svc_event.cpp, ClearEvent), another handle gives InvalidHandle.
    fn clear_event(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let event = self
            .handles
            .writable_event(handle)
            .or_else(|| self.handles.readable_event(handle));
        let result = match event {
            None => RESULT_INVALID_HANDLE,
            Some(id) => {
                self.events.reset(id);
                RESULT_SUCCESS
            }
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// svcResetSignal: clears the readable event of the handle in W0. As in
    /// Eden (KReadableEvent::Reset), an event that is not signaled gives
    /// InvalidState; another handle gives InvalidHandle.
    fn reset_signal(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let result = match self.handles.readable_event(handle) {
            None => RESULT_INVALID_HANDLE,
            Some(id) if self.events.reset(id) => RESULT_SUCCESS,
            Some(_) => RESULT_INVALID_STATE,
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// Starts the wait of thread `id`, after `switch_out`: for the objects
    /// `waits_for` of svcWaitSynchronization, and until `deadline`. Threads
    /// that wake together wake in the order in which they began to wait,
    /// as in yuzu (KSynchronizationObject::NotifyAvailable goes through
    /// its waiting threads in that order).
    fn begin_wait(
        &mut self,
        id: ThreadId,
        waits_for: Option<Vec<Waitable>>,
        deadline: Option<Instant>,
    ) {
        let thread = self.threads.get_mut(&id).unwrap();
        thread.waits_for = waits_for;
        thread.deadline = deadline;
        thread.wait_order = self.next_wait;
        self.next_wait += 1;
        self.wakeup |= deadline.is_some();
    }

    /// Frees a thread without handles that exited or never started, and its
    /// thread-local region.
    fn free_thread(&mut self, id: ThreadId) {
        self.threads.remove(&id);
        self.scheduler.remove(id);
    }

    /// Saves the context of the thread that `core` runs, and gives the
    /// thread `state`. Gives the thread.
    fn switch_out(
        &mut self,
        vcpu: &Vcpu<'_>,
        core: usize,
        state: State,
    ) -> Result<ThreadId, Error> {
        let context = ThreadContext::save(vcpu)?;
        let id = self.scheduler.stop_running(core, state);
        if self.pinned[core] == Some(id) {
            self.pinned[core] = None;
        }
        self.threads.get_mut(&id).unwrap().context = Some(context);
        // A thread that moved while it ran, and yields, runs on its new
        // core.
        let home = self.scheduler.core(id).unwrap();
        if state == State::Runnable && home != core {
            self.wake_core(home);
        }
        Ok(id)
    }

    /// Before a run on the cores: the main thread is runnable with
    /// `context`, and no core runs it.
    pub fn prepare_main_thread(&mut self, context: ThreadContext) {
        self.scheduler
            .stop_running(self.settings.main_thread_core, State::Runnable);
        self.threads.get_mut(&MAIN_THREAD).unwrap().context = Some(context);
    }

    /// Starts the next thread of `core` on `vcpu`: loads its context, and
    /// sets the vCPU to enter it through `entry`, an EL1 address with an
    /// `eret`. False if the core has no runnable thread.
    pub fn enter_next(
        &mut self,
        core: usize,
        vcpu: &mut Vcpu<'_>,
        entry: u64,
    ) -> Result<bool, Error> {
        let Some(id) = self.scheduler.take_next(core) else {
            return Ok(false);
        };
        let context = self.threads.get_mut(&id).unwrap().context.take();
        context
            .expect("a runnable thread has a saved context")
            .load(vcpu)?;
        vcpu.set_reg(Reg::PC, entry)?;
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H)?;
        Ok(true)
    }

    /// Makes the waiting threads whose deadline is `now` or earlier
    /// runnable, in the order of their deadlines, then of their waits. A
    /// thread in svcWaitSynchronization, or that waits for a condition
    /// variable or for the lock after the signal, gets TimedOut.
    pub fn wake_due(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (&id, thread) in &mut self.threads {
            let Some(deadline) = thread.deadline.filter(|&deadline| deadline <= now) else {
                continue;
            };
            thread.deadline = None;
            // A condition variable wait can time out before or after the
            // signal, as in Eden (ThreadQueueImplForKConditionVariable-
            // WaitConditionVariable::CancelWait).
            let restarts = std::mem::take(&mut thread.restarts);
            if (thread.waits_for.take().is_some() || thread.arbitration.take().is_some())
                && !restarts
            {
                thread.context.as_mut().unwrap().x[0] = RESULT_TIMED_OUT.into();
            }
            due.push((deadline, thread.wait_order, id));
        }
        due.sort();
        for (_, _, id) in due {
            self.make_runnable(id);
        }
    }

    /// The earliest deadline of a waiting thread.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.threads
            .values()
            .filter_map(|thread| thread.deadline)
            .min()
    }

    /// True if the running thread of `core` must stop: a runnable thread of
    /// a higher priority must preempt it, or it moved to another core. A
    /// pinned thread keeps its core. A thread that disabled its preemption
    /// becomes pinned instead, with its interrupt flag set, as Horizon pins
    /// it on an interrupt (Eden KInterruptManager::HandleInterrupt); it
    /// unpins itself with svcSynchronizePreemptionState.
    pub fn should_preempt(&mut self, core: usize) -> bool {
        if !self.scheduler.should_preempt(core) {
            return false;
        }
        let Some(id) = self.scheduler.running(core) else {
            return false;
        };
        if self.pinned[core] == Some(id) {
            return false;
        }
        let tls = self.threads[&id].tls;
        let mut count = [0; 2];
        let disabled = self
            .memory
            .read(tls + TLS_DISABLE_COUNT, &mut count)
            .is_ok()
            && u16::from_le_bytes(count) != 0;
        if disabled
            && self
                .memory
                .write(tls + TLS_INTERRUPT_FLAG, &1u16.to_le_bytes())
                .is_ok()
        {
            self.pinned[core] = Some(id);
            return false;
        }
        true
    }

    /// svcSynchronizePreemptionState: if the thread that calls is pinned,
    /// clears its interrupt flag and unpins it, and then a thread of a
    /// higher priority can preempt it (Eden svc_synchronization.cpp).
    fn synchronize_preemption_state(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        core: usize,
    ) -> Result<Next, Error> {
        if let Some(id) = self.scheduler.running(core)
            && self.pinned[core] == Some(id)
        {
            let tls = self.threads[&id].tls;
            self.memory
                .write(tls + TLS_INTERRUPT_FLAG, &0u16.to_le_bytes())?;
            self.pinned[core] = None;
            if self.scheduler.should_preempt(core) {
                self.switch_out(vcpu, core, State::Runnable)?;
                return Ok(Next::Switch);
            }
        }
        Ok(Next::Continue)
    }

    /// The cores that must stop their running thread, since the last call.
    pub fn take_preempt(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.preempt)
    }

    /// True if a thread became runnable or got a deadline since the last
    /// call.
    pub fn take_wakeup(&mut self) -> bool {
        std::mem::take(&mut self.wakeup)
    }

    /// Takes the running thread off `core`, for a thread of a higher
    /// priority or because it moved, with its context `context`.
    pub fn preempt(&mut self, core: usize, context: ThreadContext) {
        let id = self.scheduler.preempt(core);
        self.threads.get_mut(&id).unwrap().context = Some(context);
        // A thread that moved to another core runs there.
        let home = self.scheduler.core(id).unwrap();
        if home != core {
            self.wake_core(home);
        }
    }

    /// Keeps `context` as the context of the thread that `core` runs, for
    /// the thread report after the run ended.
    pub fn note_running_context(&mut self, core: usize, context: ThreadContext) {
        if let Some(id) = self.scheduler.running(core) {
            self.threads.get_mut(&id).unwrap().context = Some(context);
        }
    }

    /// The context of the thread that ended the process, at its last SVC.
    pub fn exit_context(&self) -> Option<&ThreadContext> {
        self.exit_context.as_ref()
    }

    /// How the run ended, if it did.
    pub fn outcome(&self) -> Option<&Result<(), Error>> {
        self.outcome.as_ref()
    }

    /// Ends the run with `result`, unless it already ended.
    pub fn end(&mut self, result: Result<(), Error>) {
        self.outcome.get_or_insert(result);
    }

    /// Takes how the run ended.
    pub fn take_outcome(&mut self) -> Option<Result<(), Error>> {
        self.outcome.take()
    }

    fn make_runnable(&mut self, id: ThreadId) {
        self.wakeup = true;
        if let Some(core) = self.scheduler.make_runnable(id) {
            self.preempt.push(core);
        }
    }

    /// Handles SVC `number` from the thread that `core` runs.
    pub fn dispatch(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        number: u16,
        core: usize,
    ) -> Result<Next, Error> {
        let mut args = [0; 8];
        for (n, arg) in (0..).zip(args.iter_mut()) {
            *arg = vcpu.reg(Reg::x(n))?;
        }
        let call = SvcCall { number, args };
        if self.trace.svc {
            let thread = self.scheduler.running(core).map_or(0, |id| id.0);
            (self.trace_sink)(&format!("{} thread {thread}", svc_trace_line(&call)));
        }
        self.record(call);
        let control = match number {
            SVC_EXIT_PROCESS => {
                self.exited = true;
                Control::Stop
            }
            SVC_RETURN_TO_LOADER => {
                self.exited = true;
                // The homebrew ABI: W0 is a Result code. Zero is success.
                match vcpu.reg(Reg::x(0))? as u32 {
                    0 => Control::Stop,
                    result => return Err(Error::ProgramFailed { result }),
                }
            }
            SVC_SET_HEAP_SIZE => self.set_heap_size(vcpu)?,
            SVC_SET_MEMORY_PERMISSION => self.set_memory_permission(vcpu)?,
            SVC_SET_MEMORY_ATTRIBUTE => self.set_memory_attribute(vcpu)?,
            SVC_SET_GPU_MEMORY_ATTRIBUTE => self.set_gpu_memory_attribute(vcpu)?,
            SVC_MAP_MEMORY => self.map_or_unmap_memory(vcpu, /* map= */ true)?,
            SVC_UNMAP_MEMORY => self.map_or_unmap_memory(vcpu, /* map= */ false)?,
            SVC_QUERY_MEMORY => self.query_memory(vcpu)?,
            SVC_MAP_SHARED_MEMORY => self.map_or_unmap_shared_memory(vcpu, /* map= */ true)?,
            SVC_UNMAP_SHARED_MEMORY => {
                self.map_or_unmap_shared_memory(vcpu, /* map= */ false)?
            }
            SVC_CREATE_TRANSFER_MEMORY => self.create_transfer_memory(vcpu)?,
            SVC_RESET_SIGNAL => self.reset_signal(vcpu)?,
            SVC_SIGNAL_EVENT => self.signal_event(vcpu)?,
            SVC_CLEAR_EVENT => self.clear_event(vcpu)?,
            SVC_OUTPUT_DEBUG_STRING => self.output_debug_string(vcpu)?,
            SVC_GET_INFO => self.get_info(vcpu)?,
            SVC_MAP_PHYSICAL_MEMORY => self.map_physical_memory(vcpu)?,
            SVC_UNMAP_PHYSICAL_MEMORY => self.unmap_physical_memory(vcpu)?,
            SVC_BREAK => self.break_(vcpu)?,
            SVC_ARBITRATE_LOCK => return self.arbitrate_lock(vcpu, core),
            SVC_ARBITRATE_UNLOCK => self.arbitrate_unlock(vcpu, core)?,
            SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC => {
                return self.wait_process_wide_key_atomic(vcpu, core);
            }
            SVC_WAIT_FOR_ADDRESS => return self.wait_for_address(vcpu, core),
            SVC_SIGNAL_TO_ADDRESS => return self.signal_to_address(vcpu),
            SVC_SIGNAL_PROCESS_WIDE_KEY => self.signal_process_wide_key(vcpu)?,
            SVC_CREATE_THREAD => self.create_thread(vcpu)?,
            SVC_START_THREAD => self.start_thread(vcpu, core)?,
            SVC_GET_THREAD_PRIORITY => self.get_thread_priority(vcpu, core)?,
            SVC_GET_THREAD_ID => self.get_thread_id(vcpu, core)?,
            SVC_SET_THREAD_PRIORITY => self.set_thread_priority(vcpu, core)?,
            // The index of the core, as in Eden (svc_processor.cpp). Smac
            // numbers its cores as the cores of the NPDM.
            SVC_GET_CURRENT_PROCESSOR_NUMBER => reply(vcpu, core as u32)?,
            SVC_SET_THREAD_CORE_MASK => self.set_thread_core_mask(vcpu, core)?,
            SVC_GET_THREAD_CORE_MASK => self.get_thread_core_mask(vcpu, core)?,
            SVC_SYNCHRONIZE_PREEMPTION_STATE => {
                return self.synchronize_preemption_state(vcpu, core);
            }
            SVC_EXIT_THREAD => return self.exit_thread(vcpu, core),
            SVC_SLEEP_THREAD => return self.sleep_thread(vcpu, core),
            SVC_WAIT_SYNCHRONIZATION => return self.wait_synchronization(vcpu, core),
            SVC_CANCEL_SYNCHRONIZATION => self.cancel_synchronization(vcpu, core)?,
            SVC_CLOSE_HANDLE => self.close_handle(vcpu)?,
            SVC_CONNECT_TO_NAMED_PORT => self.connect_to_named_port(vcpu)?,
            SVC_SEND_SYNC_REQUEST => return self.send_sync_request(vcpu, core),
            _ => return Err(Error::UnimplementedSvc { number }),
        };
        Ok(match control {
            Control::Continue => Next::Continue,
            Control::Stop => {
                self.exit_context = Some(ThreadContext::save(vcpu)?);
                Next::Stop
            }
        })
    }

    fn close_handle(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let result = match self.handles.close(handle) {
            None => RESULT_INVALID_HANDLE,
            Some(Object::Thread(id)) => {
                let thread = self.threads.get_mut(&id).unwrap();
                thread.handles -= 1;
                // Not started, or exited.
                let alive = !matches!(
                    self.scheduler.state(id),
                    Some(State::Created | State::Exited)
                );
                if thread.handles == 0 && !alive {
                    self.free_thread(id);
                }
                RESULT_SUCCESS
            }
            Some(Object::Session(id)) => {
                self.sessions.close_handle(id);
                RESULT_SUCCESS
            }
            // The services keep their shared memory, so its memory stays
            // for the life of the process, also where the process mapped
            // it.
            Some(Object::SharedMemory(_)) => RESULT_SUCCESS,
            // The services keep their events.
            Some(Object::ReadableEvent(_) | Object::WritableEvent(_)) => RESULT_SUCCESS,
            // A service that keeps the transfer memory keeps it locked for
            // the life of the process, as the copy of the handle in a server
            // keeps it on the console; Smac does not see when the server
            // ends.
            Some(Object::TransferMemory { kept: true, .. }) => RESULT_SUCCESS,
            // Otherwise the handle is the last reference of the transfer
            // memory, and the memory unlocks (Eden KTransferMemory::Finalize).
            Some(Object::TransferMemory { address, size, .. }) => {
                let result = self.memory.unlock_transfer_memory(address, size)?;
                if result != RESULT_SUCCESS {
                    return Err(Error::Unsupported(format!(
                        "the unlock of the transfer memory at {address:#x} gives {result:#x}"
                    )));
                }
                // The page tables changed: return through the TLB flush stub.
                vcpu.set_reg(Reg::PC, TLB_FLUSH_RETURN)?;
                RESULT_SUCCESS
            }
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Control::Continue)
    }

    /// The only named port is "sm:", the service manager.
    fn connect_to_named_port(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(1))?;
        let mut name = Vec::new();
        loop {
            if name.len() == PORT_NAME_SIZE {
                vcpu.set_reg(Reg::x(0), RESULT_MAXIMUM_EXCEEDED.into())?;
                return Ok(Control::Continue);
            }
            let mut byte = [0];
            let va = address.wrapping_add(name.len() as u64);
            self.memory.read(va, &mut byte)?;
            if byte[0] == 0 {
                break;
            }
            name.push(byte[0]);
        }
        let name = String::from_utf8_lossy(&name);
        if name != Sm::NAME {
            return Err(Error::Unimplemented(format!("named port {name}")));
        }
        let id = self.sessions.open(Box::new(Sm::default()));
        let Some(handle) = self.handles.add(Object::Session(id)) else {
            self.sessions.close_handle(id);
            // As Ryujinx (Syscall.cs, ConnectToNamedPort) does.
            vcpu.set_reg(Reg::x(0), RESULT_HANDLE_TABLE_FULL.into())?;
            return Ok(Control::Continue);
        };
        vcpu.set_reg(Reg::x(0), RESULT_SUCCESS.into())?;
        vcpu.set_reg(Reg::x(1), handle.into())?;
        Ok(Control::Continue)
    }

    fn send_sync_request(&mut self, vcpu: &mut Vcpu<'_>, core: usize) -> Result<Next, Error> {
        let handle = vcpu.reg(Reg::x(0))? as u32;
        let Some(&mut Object::Session(id)) = self.handles.get_mut(handle) else {
            vcpu.set_reg(Reg::x(0), RESULT_INVALID_HANDLE.into())?;
            return Ok(Next::Continue);
        };
        let thread = self.scheduler.running(core).map_or(0, |id| id.0);
        let mut deferral = None;
        let tls = vcpu.sys_reg(SysReg::TPIDRRO_EL0)?;
        let mut message = [0; MESSAGE_SIZE];
        self.memory.read(tls, &mut message)?;
        let trace: Option<&mut dyn FnMut(&str)> = if self.trace.ipc {
            Some(&mut *self.trace_sink)
        } else {
            None
        };
        let mut debug_texts = Vec::new();
        let mut warnings = Vec::new();
        let server = Server {
            memory: &self.memory,
            handles: &mut self.handles,
            registry: &self.registry,
            shared_memories: &mut self.shared_memories,
            clock: self.clock,
            events: &mut self.events,
            debug_texts: &mut debug_texts,
            warnings: &mut warnings,
            thread,
            deferral: &mut deferral,
        };
        let outcome = self
            .sessions
            .request(id, &message, PROCESS_ID, server, trace)?;
        for text in debug_texts {
            self.record_debug_text(text);
        }
        for text in warnings {
            self.record_warning(text);
        }
        for event in self.events.take_newly_signaled() {
            self.wake_waiters(Waitable::Event(event));
        }
        if let Some(deferral) = deferral {
            // The thread waits, and then runs the SVC again: its PC goes
            // back to the `svc` instruction, and X0 keeps the handle.
            let id = self.switch_out(vcpu, core, State::Waiting)?;
            let thread = self.threads.get_mut(&id).unwrap();
            let context = thread.context.as_mut().unwrap();
            context.pc -= 4;
            thread.restarts = true;
            let events = deferral.events.into_iter().map(Waitable::Event).collect();
            self.begin_wait(id, Some(events), deferral.until);
            return Ok(Next::Switch);
        }
        let result = match outcome {
            Outcome::Reply(reply) => {
                self.memory.write(tls, reply.as_ref())?;
                RESULT_SUCCESS
            }
            // The server closed the session and does not reply. The client
            // gets PortRemoteClosed, as in Ryujinx (ServerBase.cs and
            // KServerSession.cs).
            Outcome::Closed => RESULT_PORT_REMOTE_CLOSED,
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        Ok(Next::Continue)
    }

    /// svcGetInfo RandomEntropy (11, Switchbrew SVC page): a handle of 0
    /// and a sub-type from 0 to 3, with the checks of Ryujinx (Syscall.cs,
    /// GetInfo). Horizon gives each process random entropy to seed its
    /// random number generators, so the kernel reads 32 random bytes from
    /// the host at the first request, and gives the same values after.
    fn random_entropy(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        handle: u32,
        sub_type: u64,
    ) -> Result<Control, Error> {
        let (result, value) = if handle != 0 {
            (RESULT_INVALID_HANDLE, None)
        } else if sub_type > 3 {
            (RESULT_INVALID_COMBINATION, None)
        } else {
            let entropy = match self.entropy {
                Some(entropy) => entropy,
                None => *self.entropy.insert(host_random()?),
            };
            (RESULT_SUCCESS, Some(entropy[sub_type as usize]))
        };
        vcpu.set_reg(Reg::x(0), result.into())?;
        if let Some(value) = value {
            vcpu.set_reg(Reg::x(1), value)?;
        }
        Ok(Control::Continue)
    }

    fn output_debug_string(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        let address = vcpu.reg(Reg::x(0))?;
        let size = vcpu.reg(Reg::x(1))?;
        let text = debug_text(&self.memory, address, size)?;
        self.record_debug_text(text);
        vcpu.set_reg(Reg::x(0), RESULT_SUCCESS.into())?;
        Ok(Control::Continue)
    }
}

/// The new value of SignalAndModifyByWaitingCountIfEqual for `waiters`
/// threads that wait at the address (Eden k_address_arbiter.cpp): the value
/// plus 1 with no waiter; with waiters, the value minus 2 for a `count` that
/// is not positive, minus 1 if all of them wake, and the value itself if
/// some stay.
fn modified_by_waiting_count(value: u32, count: i32, waiters: usize) -> u32 {
    if waiters == 0 {
        value.wrapping_add(1)
    } else if count <= 0 {
        value.wrapping_sub(2)
    } else if waiters <= count as usize {
        value.wrapping_sub(1)
    } else {
        value
    }
}

/// A trace line on the standard error: the seconds since the kernel
/// started, to the millisecond, then the line.
fn timed_line(elapsed: Duration, line: &str) -> String {
    format!("[{:9.3}] {line}", elapsed.as_secs_f64())
}

/// Four random u64 values from the host's /dev/urandom.
fn host_random() -> Result<[u64; 4], Error> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| Error::Unsupported(format!("cannot read /dev/urandom: {error}")))?;
    Ok(std::array::from_fn(|i| {
        u64::from_le_bytes(bytes[8 * i..8 * i + 8].try_into().unwrap())
    }))
}

/// The svcGetInfo info of the current process for `info_type`, or `None`
/// if the kernel does not implement the type. The types are those of the
/// Switchbrew SVC page (InfoType), and the values those of Ryujinx
/// (Syscall.cs, GetInfo).
fn process_info(info_type: u32) -> Option<u64> {
    Some(match info_type {
        2 => ALIAS_REGION.start,
        3 => ALIAS_REGION.size,
        4 => HEAP_REGION.start,
        5 => HEAP_REGION.size,
        12 => ASLR_REGION.start,
        13 => ASLR_REGION.size,
        14 => STACK_REGION.start,
        15 => STACK_REGION.size,
        // AliasRegionExtraSize ([18.0.0+]): Smac creates processes without
        // CreateProcess flag bit 13 (EnableAliasRegionExtraSize), so it is
        // 0, as in Ryujinx (KPageTableBase.cs, InitializeForProcess).
        28 => 0,
        // The [S2] types: RemoteRegionAddress and RemoteRegionSize.
        29 => REMOTE_REGION.start,
        30 => REMOTE_REGION.size,
        // RemoteMemoryUsage and RemoteMemoryUsagePeak: Smac does not
        // implement svcMapRemoteMemory, so no remote memory is mapped.
        31 | 32 => 0,
        // ProcessPageSize: the guest page tables use the 4 KiB granule.
        33 => mmu::GRANULE,
        _ => return None,
    })
}

/// Adds `item` at the back of `queue`, and removes the front item if the
/// queue then has more than `limit` items.
fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, limit: usize) {
    if queue.len() == limit {
        queue.pop_front();
    }
    queue.push_back(item);
}

/// The first `DEBUG_TEXT_LIMIT` bytes of the svcOutputDebugString text of
/// `size` bytes at `address`.
fn debug_text(memory: &impl UserMemory, address: u64, size: u64) -> Result<String, Error> {
    let bytes = read_user_bytes(memory, address, size.min(DEBUG_TEXT_LIMIT))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Writes `result` to W0, and the thread continues.
fn reply(vcpu: &mut Vcpu<'_>, result: u32) -> Result<Control, Error> {
    vcpu.set_reg(Reg::x(0), result.into())?;
    Ok(Control::Continue)
}

/// Writes `result` to W0, and the thread continues.
fn continue_with(vcpu: &mut Vcpu<'_>, result: u32) -> Result<Next, Error> {
    vcpu.set_reg(Reg::x(0), result.into())?;
    Ok(Next::Continue)
}

/// Reads `size` bytes at the guest virtual address `address`, in pieces of
/// `READ_CHUNK` bytes.
fn read_user_bytes(memory: &impl UserMemory, address: u64, size: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut chunk = [0; READ_CHUNK];
    while (bytes.len() as u64) < size {
        let offset = bytes.len() as u64;
        let len = (size - offset).min(READ_CHUNK as u64) as usize;
        let va = address
            .checked_add(offset)
            .ok_or(Error::InvalidUserAddress {
                va: address,
                len: size,
            })?;
        memory.read(va, &mut chunk[..len])?;
        bytes.extend_from_slice(&chunk[..len]);
    }
    Ok(bytes)
}

impl<M: UserMemory> HostCallHandler for Kernel<M> {
    fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
        Err(Error::UnimplementedHostCall { immediate })
    }

    fn exception_places(&mut self, vcpu: &Vcpu<'_>) -> Result<Vec<String>, Error> {
        self.exception_site(vcpu)
    }

    /// The SVCs of a process that runs on one vCPU, as the main thread on
    /// its core. An SVC that switches threads needs the cores of
    /// `smac::cores`.
    fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
        match self.dispatch(vcpu, number, self.settings.main_thread_core)? {
            Next::Continue => Ok(Control::Continue),
            Next::Stop => Ok(Control::Stop),
            Next::Switch => Err(Error::Unsupported(format!(
                "SVC {number:#04x} switches threads, which needs smac::cores::run"
            ))),
        }
    }

    /// The counter registers: CNTFRQ_EL0 gives the frequency of the clock
    /// of the process, and
    /// CNTPCT_EL0 and CNTVCT_EL0 give the clock of the process. Other
    /// accesses are unimplemented.
    fn system_register_trap(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        access: SystemRegisterAccess,
    ) -> Result<Option<Control>, Error> {
        let value = match access.register {
            _ if !access.read => None,
            SystemRegister::CNTFRQ_EL0 => Some(self.clock.frequency()),
            SystemRegister::CNTPCT_EL0 | SystemRegister::CNTVCT_EL0 => Some(self.clock.ticks()),
            _ => None,
        };
        let Some(value) = value else {
            let direction = if access.read { "read" } else { "write" };
            return Err(Error::Unimplemented(format!(
                "EL0 {direction} of system register {}",
                access.register
            )));
        };
        // Rt 31 is XZR: the value goes nowhere.
        if access.rt != 31 {
            vcpu.set_reg(Reg::x(access.rt), value)?;
        }
        let next = vcpu.sys_reg(SysReg::ELR_EL1)? + 4;
        vcpu.set_sys_reg(SysReg::ELR_EL1, next)?;
        Ok(Some(Control::Continue))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::console::Console;
    use crate::loader::NRO_SETTINGS;

    #[test]
    fn a_trace_line_starts_with_the_seconds_since_the_start() {
        assert_eq!(
            timed_line(Duration::from_millis(12_345), "svc 0x29"),
            "[   12.345] svc 0x29"
        );
    }

    /// With waiters, a count that is not positive takes 2 off the value; a
    /// count that wakes all of them takes 1 off; a count that leaves some
    /// keeps the value. With no waiter, the value grows by 1.
    #[test]
    fn signal_and_modify_by_waiting_count_follows_the_waiters() {
        assert_eq!(modified_by_waiting_count(7, 1, 0), 8);
        assert_eq!(modified_by_waiting_count(7, 0, 0), 8);
        assert_eq!(modified_by_waiting_count(7, -1, 3), 5);
        assert_eq!(modified_by_waiting_count(7, 0, 1), 5);
        assert_eq!(modified_by_waiting_count(7, 3, 3), 6);
        assert_eq!(modified_by_waiting_count(7, 4, 3), 6);
        assert_eq!(modified_by_waiting_count(7, 2, 3), 7);
        assert_eq!(modified_by_waiting_count(0, 1, 1), u32::MAX);
    }

    /// `size` bytes at `base`, where byte `i` is `i % 251`. It records each
    /// read.
    struct FakeMemory {
        base: u64,
        size: u64,
        reads: RefCell<Vec<(u64, usize)>>,
        /// The shared memory updates, in order.
        updates: RefCell<Vec<(SharedMemoryId, u64, Vec<u64>)>>,
        /// The writes through `write_mapped`, in order.
        mapped_writes: RefCell<Vec<(u64, Vec<u8>)>>,
    }

    impl FakeMemory {
        fn new(base: u64, size: u64) -> FakeMemory {
            FakeMemory {
                base,
                size,
                reads: RefCell::new(Vec::new()),
                updates: RefCell::new(Vec::new()),
                mapped_writes: RefCell::new(Vec::new()),
            }
        }
    }

    impl UserMemory for FakeMemory {
        fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error> {
            // A broken read loop fails here, and does not run and allocate
            // for ever.
            assert!(self.reads.borrow().len() < 64, "more than 64 reads");
            self.reads.borrow_mut().push((va, bytes.len()));
            let invalid = Error::InvalidUserAddress {
                va,
                len: bytes.len() as u64,
            };
            let offset = va.checked_sub(self.base).ok_or(invalid.clone())?;
            if offset + bytes.len() as u64 > self.size {
                return Err(invalid);
            }
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = ((offset + i as u64) % 251) as u8;
            }
            Ok(())
        }

        fn write(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
            Err(Error::InvalidUserWrite {
                va,
                len: bytes.len() as u64,
            })
        }

        fn write_mapped(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
            self.mapped_writes.borrow_mut().push((va, bytes.to_vec()));
            Ok(())
        }

        fn query(&self, _va: u64) -> MemoryInfo {
            let regions = crate::memory_map::Regions::PROCESS;
            crate::memory_map::MemoryMap::new(crate::layout::ADDRESS_SPACE, regions).query(0)
        }

        fn set_permission(&self, _: u64, _: u64, _: Permission) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn set_attribute(&self, _: u64, _: u64, _: u32, _: u32) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn set_gpu_attribute(&self, _: u64, _: u64, _: u32, _: u32) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn set_heap_size(&self, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn heap_size(&self) -> u64 {
            0
        }

        fn map_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn unmap_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn create_shared_memory(&self, _: u64) -> Result<SharedMemoryId, Error> {
            Ok(SharedMemoryId(0))
        }

        fn write_shared_memory(&self, _: SharedMemoryId, _: u64, _: &[u8]) -> Result<(), Error> {
            Ok(())
        }

        fn map_shared_memory(
            &self,
            _: SharedMemoryId,
            _: u64,
            _: u64,
            _: Permission,
        ) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn unmap_shared_memory(&self, _: SharedMemoryId, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn update_shared_memory(
            &self,
            id: SharedMemoryId,
            offset: u64,
            words: &[u64],
        ) -> Result<(), Error> {
            self.updates.borrow_mut().push((id, offset, words.to_vec()));
            Ok(())
        }

        fn lock_transfer_memory(&self, _: u64, _: u64, _: Permission) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn unlock_transfer_memory(&self, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn map_physical_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn unmap_physical_memory(&self, _: u64, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn physical_memory_size(&self) -> u64 {
            0
        }

        fn load_u32(&self, _: u64) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }

        fn update_u32(&self, _: u64, _: &mut dyn FnMut(u32) -> u32) -> Result<u32, Error> {
            Err(Error::Unsupported("no memory map".into()))
        }
    }

    /// A task runs when it is due, then each period; it writes to a shared
    /// memory only after a service created it; and a late task runs once.
    #[test]
    fn periodic_tasks_run_when_due_and_write_shared_memory() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        // Only the task of the test, without the hid task of the kernel.
        kernel.tasks.clear();
        let period = Duration::from_millis(4);
        let mut count = 0;
        kernel.add_periodic_task(
            period,
            Box::new(move |context| {
                count += 1;
                context.update_shared_memory("test", 8, &[count])?;
                Ok(())
            }),
        );
        let due = kernel.next_task().unwrap();
        kernel.run_due_tasks(due - Duration::from_nanos(1)).unwrap();
        assert_eq!(kernel.next_task(), Some(due));
        // Due, but no shared memory "test" yet.
        kernel.run_due_tasks(due).unwrap();
        assert_eq!(kernel.next_task(), Some(due + period));
        assert!(kernel.memory.updates.borrow().is_empty());
        let shared = kernel
            .shared_memories
            .get_or_create(&kernel.memory, "test", 0x1000, Permission::READ, &Vec::new)
            .unwrap();
        kernel.run_due_tasks(due + period).unwrap();
        assert_eq!(*kernel.memory.updates.borrow(), [(shared.id, 8, vec![2])]);
        // Late by ten periods: it runs once, and is due a period after now.
        let late = due + 12 * period;
        kernel.run_due_tasks(late).unwrap();
        assert_eq!(kernel.memory.updates.borrow().len(), 2);
        assert_eq!(kernel.next_task(), Some(late + period));
    }

    /// The vertical sync task of the kernel signals the vsync events of the
    /// graphics of the applet.
    #[test]
    fn the_vertical_sync_signals_the_vsync_events() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        let event = kernel.events.create();
        kernel.applet.graphics().vsync.add(event);
        kernel
            .run_due_tasks(Instant::now() + compositor::VSYNC_PERIOD)
            .unwrap();
        assert!(kernel.events.is_signaled(event));
    }

    /// The sync point server task of the kernel serves the sync point
    /// memory that GraphicsSupervisor 204 attaches.
    #[test]
    fn the_sync_point_server_serves_the_attached_memory() {
        let mut kernel = Kernel::new(FakeMemory::new(0x1000_0000, 0x4000), NRO_SETTINGS);
        let notify = kernel.events.create();
        let server = kernel.applet.graphics().syncpt_server.clone();
        assert!(server.attach(0x1000_0000, 0x1000_2000, 64, notify));
        kernel
            .run_due_tasks(Instant::now() + crate::gsv::SYNCPT_POLL_PERIOD)
            .unwrap();
        // The reads give a pattern, so the armed bits of the client differ
        // from those of the server, which copies them and notifies.
        assert!(kernel.events.is_signaled(notify));
        let writes = kernel.memory.mapped_writes.borrow();
        let bits = writes.iter().find(|(va, _)| *va == 0x1000_3100).unwrap();
        assert_eq!(bits.1, pattern(0x108)[0x100..]);
    }

    fn pattern(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i % 251) as u8).collect()
    }

    /// Adds thread `id` to `kernel`, waiting on core 1 with priority 44,
    /// until `deadline`, as its wait number `wait_order`.
    fn add_waiting_thread(
        kernel: &mut Kernel<FakeMemory>,
        id: u64,
        deadline: Instant,
        wait_order: u64,
    ) {
        let id = ThreadId(id);
        kernel.scheduler.add(id, /* priority= */ 44, /* core= */ 1);
        kernel.scheduler.make_runnable(id);
        kernel.scheduler.take_next(1);
        kernel.scheduler.stop_running(1, State::Waiting);
        let thread = Thread {
            context: Some(ThreadContext::new(
                /* entry= */ 0, /* argument= */ 0, /* stack_top= */ 0,
                /* tls= */ 0,
            )),
            deadline: Some(deadline),
            waits_for: None,
            arbitration: None,
            wait_order,
            tls: 0,
            handles: 1,
            wait_cancelled: false,
            restarts: false,
        };
        kernel.threads.insert(id, thread);
    }

    /// The main thread has the priority and the core of the settings, and
    /// the core is the default core.
    #[test]
    fn the_main_thread_has_the_priority_and_core_of_the_settings() {
        let settings = ProcessSettings {
            console: Console::Switch2,
            main_thread_priority: 0x31,
            main_thread_core: 3,
            ..NRO_SETTINGS
        };
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), settings);
        assert_eq!(kernel.scheduler.running(3), Some(MAIN_THREAD));
        assert_eq!(kernel.settings.main_thread_core, 3);
        kernel.prepare_main_thread(ThreadContext::new(0, 0, 0, 0));
        assert_eq!(kernel.scheduler.state(MAIN_THREAD), Some(State::Runnable));
        // A thread of priority 0x30 on core 3 runs before the main thread,
        // and one of priority 0x32 after it.
        for (id, priority) in [(2, 0x32), (3, 0x30)] {
            kernel.scheduler.add(ThreadId(id), priority, 3);
            kernel.scheduler.make_runnable(ThreadId(id));
        }
        let order: Vec<_> = (0..3)
            .map(|_| {
                let id = kernel.scheduler.take_next(3).unwrap();
                kernel.scheduler.stop_running(3, State::Exited);
                id.0
            })
            .collect();
        assert_eq!(order, [3, MAIN_THREAD.0, 2]);
    }

    /// The code and the stack of an image can be larger than the memory
    /// that the process can use, for example with a large BSS. Then the
    /// process has no room for a heap.
    #[test]
    fn the_max_heap_size_leaves_room_for_the_code_and_the_stack() {
        let settings = |startup_memory| ProcessSettings {
            startup_memory,
            ..NRO_SETTINGS
        };
        let kernel = Kernel::new(FakeMemory::new(0, 0), settings(0x40_0000));
        assert_eq!(kernel.max_heap_size(), (8 << 30) - 0x40_0000);
        let kernel = Kernel::new(FakeMemory::new(0, 0), settings(12 << 30));
        assert_eq!(kernel.max_heap_size(), 0);
    }

    /// Threads that are due in one pass wake in the order of their
    /// deadlines, then of their waits, not of their IDs.
    #[test]
    fn due_threads_wake_in_the_order_of_deadlines_then_waits() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        let start = Instant::now();
        let later = start + Duration::from_millis(1);
        add_waiting_thread(&mut kernel, 2, later, 5);
        add_waiting_thread(&mut kernel, 3, start, 9);
        add_waiting_thread(&mut kernel, 4, start, 7);
        kernel.wake_due(later);
        let order: Vec<_> = (0..3)
            .map(|_| {
                let id = kernel.scheduler.take_next(1).unwrap();
                kernel.scheduler.stop_running(1, State::Exited);
                id.0
            })
            .collect();
        assert_eq!(order, [4, 3, 2]);
    }

    /// The report names the state, priority and core of a thread, the
    /// events that it waits for with the label of each, and its deadline.
    #[test]
    fn the_thread_report_names_what_a_thread_waits_for() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        add_waiting_thread(&mut kernel, 2, Instant::now() + Duration::from_secs(60), 1);
        let labeled = kernel.events.create();
        kernel.events.set_label(labeled, "hid 100".to_string());
        let unlabeled = kernel.events.create();
        kernel.events.signal(unlabeled);
        kernel.threads.get_mut(&ThreadId(2)).unwrap().waits_for =
            Some(vec![Waitable::Event(labeled), Waitable::Event(unlabeled)]);
        let report = kernel.thread_report();
        let line = report
            .iter()
            .find(|line| line.starts_with("thread 2 "))
            .unwrap();
        assert!(
            line.starts_with(
                "thread 2 Some(Waiting) priority Some(44) core Some(1), waits for [event 0 (hid 100, clear), \
                 event 1 (kernel, signaled)], wakes in "
            ),
            "{line}"
        );
        assert!(line.contains("; at "), "{line}");
    }

    #[test]
    fn svc_history_keeps_the_last_svcs() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        for number in 0..SVC_HISTORY as u16 + 6 {
            kernel.record(SvcCall {
                number,
                args: [number.into(); 8],
            });
        }
        let numbers: Vec<u16> = kernel
            .svc_history()
            .iter()
            .map(|call| call.number)
            .collect();
        let expected: Vec<u16> = (6..SVC_HISTORY as u16 + 6).collect();
        assert_eq!(numbers, expected);
        assert_eq!(kernel.svc_history()[0].args, [6; 8]);
    }

    #[test]
    fn debug_text_keeps_the_first_bytes_and_reads_no_more() {
        let memory = FakeMemory::new(0x1000, 0x10_0000);
        let text = debug_text(&memory, 0x1000, u64::MAX).unwrap();
        assert_eq!(text, String::from_utf8_lossy(&pattern(64 * 1024)));
        assert_eq!(memory.reads.borrow().len(), 16);
    }

    #[test]
    fn the_debug_sink_gets_each_text() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        let texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&texts);
        kernel.set_debug_sink(move |text| sink.lock().unwrap().push(text.to_string()));
        for n in 0..DEBUG_OUTPUT_HISTORY + 1 {
            kernel.record_debug_text(n.to_string());
        }
        assert_eq!(texts.lock().unwrap().len(), DEBUG_OUTPUT_HISTORY + 1);
        assert_eq!(texts.lock().unwrap()[0], "0");
    }

    #[test]
    fn the_warning_sink_gets_each_warning() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        let texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&texts);
        kernel.set_warning_sink(move |text| sink.lock().unwrap().push(text.to_string()));
        kernel.record_warning("first".to_string());
        kernel.record_warning("second".to_string());
        assert_eq!(*texts.lock().unwrap(), ["first", "second"]);
        assert_eq!(kernel.warnings(), &["first", "second"]);
    }

    #[test]
    fn debug_output_keeps_the_last_texts() {
        let mut kernel = Kernel::new(FakeMemory::new(0, 0), NRO_SETTINGS);
        for n in 0..DEBUG_OUTPUT_HISTORY + 6 {
            kernel.record_debug_text(n.to_string());
        }
        let expected: Vec<String> = (6..DEBUG_OUTPUT_HISTORY + 6)
            .map(|n| n.to_string())
            .collect();
        assert_eq!(kernel.debug_output(), &expected);
    }

    #[test]
    fn trace_is_on_for_a_variable_that_is_1() {
        let trace = Trace::from_variables(|name| match name {
            "SMAC_TRACE_SVC" => Some("1".into()),
            "SMAC_TRACE_IPC" => Some("yes".into()),
            _ => None,
        });
        assert_eq!(
            trace,
            Trace {
                svc: true,
                ipc: false
            }
        );
        assert_eq!(Trace::from_variables(|_| None), Trace::default());
    }

    #[test]
    fn svc_trace_line_has_the_number_the_name_and_four_arguments() {
        let call = SvcCall {
            number: 0x29,
            args: [0x10, 2, 0xffff_8001, 0, 9, 9, 9, 9],
        };
        assert_eq!(
            svc_trace_line(&call),
            "svc 0x29 GetInfo x0=0x10 x1=0x2 x2=0xffff8001 x3=0x0"
        );
        let unknown = SvcCall {
            number: 0x55,
            args: [0; 8],
        };
        assert_eq!(
            svc_trace_line(&unknown),
            "svc 0x55 ? x0=0x0 x1=0x0 x2=0x0 x3=0x0"
        );
    }

    #[test]
    fn process_info_gives_the_regions_of_the_layout() {
        // InfoType values from the Switchbrew SVC page.
        let info: Vec<_> = [2, 3, 4, 5, 12, 13, 14, 15, 28, 29, 30, 31, 32, 33]
            .into_iter()
            .map(|info_type| process_info(info_type).unwrap())
            .collect();
        assert_eq!(
            info,
            [
                ALIAS_REGION.start,
                ALIAS_REGION.size,
                HEAP_REGION.start,
                HEAP_REGION.size,
                ASLR_REGION.start,
                ASLR_REGION.size,
                STACK_REGION.start,
                STACK_REGION.size,
                0,
                REMOTE_REGION.start,
                REMOTE_REGION.size,
                0,
                0,
                0x1000,
            ]
        );
        // TotalMemorySize is not implemented.
        assert_eq!(process_info(6), None);
    }

    #[test]
    fn reads_in_4_kib_pieces() {
        let memory = FakeMemory::new(0x1000, 0x2000);
        let bytes = read_user_bytes(&memory, 0x1000, 5000).unwrap();
        assert_eq!(bytes, pattern(5000));
        assert_eq!(*memory.reads.borrow(), [(0x1000, 4096), (0x2000, 904)]);
    }

    #[test]
    fn size_zero_reads_nothing() {
        let memory = FakeMemory::new(0x1000, 0x1000);
        assert_eq!(read_user_bytes(&memory, 0, 0).unwrap(), [0_u8; 0]);
        assert!(memory.reads.borrow().is_empty());
    }

    #[test]
    fn stops_at_the_first_piece_that_cannot_be_read() {
        // A huge size: the read stops after the memory, so the host does
        // not allocate the size.
        let memory = FakeMemory::new(0x1000, 0x2000);
        let error = read_user_bytes(&memory, 0x1000, u64::MAX).unwrap_err();
        assert_eq!(
            error,
            Error::InvalidUserAddress {
                va: 0x3000,
                len: 4096
            }
        );
        assert_eq!(memory.reads.borrow().len(), 3);
    }

    #[test]
    fn address_that_wraps_is_an_error() {
        let base = u64::MAX - 0xfff;
        let memory = FakeMemory::new(base, 0x1000);
        let error = read_user_bytes(&memory, base, 0x2000).unwrap_err();
        assert_eq!(
            error,
            Error::InvalidUserAddress {
                va: base,
                len: 0x2000
            }
        );
    }
}

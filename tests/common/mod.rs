// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Code that the integration tests share. Each test binary uses a part of it.

#![allow(dead_code, unused_macros, unused_imports)]

pub mod homebrew;
pub mod nup;

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use smac::compositor::Frame;
use smac::context::ThreadContext;
use smac::cores;
use smac::event::EventId;
use smac::fsp;
use smac::gamepads::{GamepadEvent, GamepadPlayer, Gamepads};
use smac::hv::{
    Control, Error, GuestMemory, HostCallHandler, PAGE_SIZE, Permissions, Reg, SysReg, Vcpu, Vm,
    run_until_stop,
};
use smac::ipc::{Reply, Request};
use smac::kernel::{Kernel, SvcCall, Trace};
use smac::keyboard::{KeyEvent, Keyboard};
use smac::layout::{ADDRESS_SPACE, CODE_START};
use smac::loader;
use smac::mapping::Mapping;
use smac::memory_map::{MemoryMap, Permission, Regions};
use smac::mmu::{self, Access, PageTables};
use smac::npdm::Npdm;
use smac::nro::Nro;
use smac::nso::Nso;
use smac::process::{Process, ProcessMemory};
use smac::program::Program;
use smac::romfs::RomFs;
use smac::save_data::Saves;
use smac::service::{Command, Context, Deferral, Registry, Service};
use smac::syndrome::SystemRegisterAccess;
use smac::{boot, vectors};

/// The IPA where `run_guest` loads a program.
pub const LOAD_IPA: u64 = 0x4000_0000;

/// The IPA of the vector table (`smac::vectors`) that `run_guest` maps.
/// VBAR_EL1 holds it.
pub const VECTORS_IPA: u64 = 0x4002_0000;

/// EL1h with D, A, I and F masked: the state that `run_guest` starts in.
pub const CPSR_EL1H: u64 = 0x3c5;

/// The longest time that `run_guest` lets a guest run, and the time limit
/// of `run_nro`. A test guest needs a few milliseconds, so a guest that
/// runs longer is in a loop, for example an exception in the vector table
/// that causes the same exception again.
pub const DEADLINE: Duration = Duration::from_secs(2);

/// Hypervisor.framework allows one VM for each process, and the tests of a
/// binary run in one process. A test holds this lock while it has a VM.
static ONE_VM: Mutex<()> = Mutex::new(());

pub fn one_vm() -> MutexGuard<'static, ()> {
    ONE_VM
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The registers of a guest when it stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registers {
    pub x: [u64; 31],
    pub pc: u64,
    pub cpsr: u64,
}

/// The address of the boot stub (`smac::boot`), in the page of the vector
/// table.
pub const BOOT_VA: u64 = VECTORS_IPA + 0x800;

/// How `run` starts a guest.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// EL1h with the MMU off.
    MmuOff,
    /// EL1h with the MMU on.
    El1,
    /// EL0 with the MMU on, through the boot stub.
    El0,
}

/// The stage 1 tables of `run_guest_with_mmu` and `run_el0_guest`. For EL0,
/// the code and data pages are user pages.
fn stage_1_tables(mode: Mode) -> PageTables {
    let (code, data) = if mode == Mode::El0 {
        (Access::UserReadExecute, Access::UserReadWrite)
    } else {
        (Access::ReadExecute, Access::ReadWrite)
    };
    let page = mmu::GRANULE;
    let mut tables = PageTables::new(TABLES_IPA).unwrap();
    tables.map_identity(CODE_VA, page, code).unwrap();
    tables.map_identity(DATA_VA, 2 * page, data).unwrap();
    tables
        .map_identity(KERNEL_DATA_VA, page, Access::ReadWrite)
        .unwrap();
    tables
        .map_identity(VECTORS_IPA, page, Access::ReadExecute)
        .unwrap();
    tables.map_identity(NO_MEMORY_VA, page, data).unwrap();
    tables.map(REMAPPED_VA, REMAPPED_IPA, page, data).unwrap();
    assert!(tables.size() <= PAGE_SIZE as u64);
    tables
}

/// A host call handler that knows no host calls.
pub struct NoHostCalls;

impl HostCallHandler for NoHostCalls {
    fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
        Err(Error::UnimplementedHostCall { immediate })
    }
}

/// Stops at `hvc #0` and gives every other host call and every supervisor
/// call to the inner handler.
struct StopAtHvc0<'h, H>(&'h mut H);

impl<H: HostCallHandler> HostCallHandler for StopAtHvc0<'_, H> {
    fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
        match immediate {
            0 => Ok(Control::Stop),
            _ => self.0.host_call(vcpu, immediate),
        }
    }

    fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
        self.0.supervisor_call(vcpu, number)
    }

    fn system_register_trap(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        access: SystemRegisterAccess,
    ) -> Result<Option<Control>, Error> {
        self.0.system_register_trap(vcpu, access)
    }
}

// The memory of `run_guest_with_mmu`. The stage 1 tables map each of these
// virtual addresses to the same IPA, except `REMAPPED_VA`.

/// The code page: read and execute. The program must fit in 4 KiB.
pub const CODE_VA: u64 = LOAD_IPA;
/// Two data pages: read and write.
pub const DATA_VA: u64 = LOAD_IPA + 0x1000;
/// A page of guest memory that the stage 1 tables do not map.
pub const UNMAPPED_VA: u64 = LOAD_IPA + 0x3000;
/// A read and write page of guest memory that only EL1 can access.
pub const KERNEL_DATA_VA: u64 = LOAD_IPA + 0x4000;
/// The size of the guest memory at `LOAD_IPA`.
pub const RAM_SIZE: usize = 2 * PAGE_SIZE;
/// A read and write page in the stage 1 tables with no guest memory behind
/// it, so an access is a stage 2 fault.
pub const NO_MEMORY_VA: u64 = 0x4800_0000;
/// A read and write page that the stage 1 tables map to `REMAPPED_IPA`,
/// which has no guest memory.
pub const REMAPPED_VA: u64 = 0x4800_1000;
pub const REMAPPED_IPA: u64 = 0x4900_0000;
/// The IPA of the stage 1 tables. The guest can only read this memory.
pub const TABLES_IPA: u64 = 0x4003_0000;

/// The IPA where `run_el0_process` puts heap blocks: after the other
/// memory of the harness.
pub const HEAP_IPA: u64 = 0x1_0000_0000;

/// X0 and X1 when an EL0 program starts.
pub const EL0_X0: u64 = 0x0123_4567_89ab_cdef;
pub const EL0_X1: u64 = u64::MAX;

/// SP_EL0 when an EL0 program starts: the end of the data pages.
pub const EL0_SP: u64 = DATA_VA + 0x2000;

/// TPIDRRO_EL0 when an EL0 program starts.
pub const EL0_TPIDRRO: u64 = DATA_VA + 0x200;

/// Like `run_guest`, but with the stage 1 MMU on from the first instruction.
pub fn run_guest_with_mmu(
    program: &[u8],
    handler: &mut impl HostCallHandler,
) -> Result<Registers, Error> {
    run(program, handler, Mode::El1)
}

/// Like `run_guest_with_mmu`, but the program runs at EL0: the code page
/// is an EL0 read and execute page, and the data pages are EL0 read and
/// write pages. The vCPU starts at EL1 at `BOOT_VA`, and the boot stub
/// enters EL0 at `CODE_VA` with X0 `EL0_X0`, X1 `EL0_X1`, SP `EL0_SP` and
/// TPIDRRO_EL0 `EL0_TPIDRRO`. An EL0 program cannot make host calls (HVC at
/// EL0 is undefined), so the run ends when the handler returns
/// `Control::Stop` or with an error.
pub fn run_el0_guest(
    program: &[u8],
    handler: &mut impl HostCallHandler,
) -> Result<Registers, Error> {
    run(program, handler, Mode::El0)
}

/// What `run_el0_process` and `run_nro` give back.
pub struct Run {
    pub result: Result<Registers, Error>,
    /// The texts from svcOutputDebugString.
    pub debug_output: Vec<String>,
    /// The warnings of the services (`Kernel::warnings`).
    pub warnings: Vec<String>,
    /// True after the process ended (`Kernel::exited`).
    pub exited: bool,
    /// The SVCs that the kernel received, oldest first.
    pub svc_history: Vec<SvcCall>,
    /// How long the guest ran.
    pub duration: Duration,
}

/// Like `run_el0_guest`, with the HLE kernel (`smac::kernel`) as the
/// handler. The kernel reads guest memory through the stage 1 tables, with
/// `smac::process::ProcessMemory`.
pub fn run_el0_process(program: &[u8]) -> Result<Run, Error> {
    let _lock = one_vm();
    let vm = Vm::new()?;
    let Guest {
        ram,
        _vectors,
        tables,
        table_memory,
        mut vcpu,
    } = boot(&vm, program, Mode::El0)?;
    // The harness memory has no memory states, so the map is empty.
    let map = MemoryMap::new(ADDRESS_SPACE, Regions::PROCESS);
    let memory = ProcessMemory::new(
        &vm,
        tables.unwrap(),
        table_memory.unwrap(),
        vec![ram],
        map,
        HEAP_IPA,
        /* physical_window= */ 0,
    );
    let mut kernel = Kernel::new(memory, loader::NRO_SETTINGS);
    let start = Instant::now();
    let result = execute(&mut vcpu, &mut kernel);
    Ok(Run {
        result,
        debug_output: kernel.debug_output().iter().cloned().collect(),
        warnings: kernel.warnings().iter().cloned().collect(),
        exited: kernel.exited(),
        svc_history: kernel.svc_history().iter().copied().collect(),
        duration: start.elapsed(),
    })
}

/// The resident memory of this process in bytes, from `ps`.
pub fn resident_bytes() -> u64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    let kib: u64 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kib * 1024
}

/// The addresses of an NRO from `nro`: the program in the second text
/// page, then a read-only page, a data page and the BSS.
pub const NRO_PROGRAM_VA: u64 = CODE_START + 0x1000;
pub const NRO_RO_VA: u64 = CODE_START + 0x2000;
pub const NRO_DATA_VA: u64 = CODE_START + 0x3000;
pub const NRO_BSS_VA: u64 = CODE_START + 0x4000;
pub const NRO_BSS_SIZE: u64 = 0x1800;

/// The bytes of the read-only page and of the data page of an NRO from
/// `nro`.
pub const NRO_RO_BYTE: u8 = b'R';
pub const NRO_DATA_BYTE: u8 = b'D';

/// An NRO with `program` (at most 4 KiB) in the second page of the text
/// segment. The first page is the header, and it starts with `b .+0x1000`
/// (0x14000400, from clang -c), so the entry goes to the program.
pub fn nro(program: &[u8]) -> Vec<u8> {
    assert!(
        program.len() <= 0x1000,
        "the program does not fit in a page"
    );
    let mut bytes = vec![0; 0x4000];
    bytes[..4].copy_from_slice(&0x1400_0400_u32.to_le_bytes());
    bytes[0x10..0x14].copy_from_slice(b"NRO0");
    let header = [
        (0x18, 0x4000), // size
        (0x20, 0),      // text
        (0x24, 0x2000),
        (0x28, 0x2000), // read-only
        (0x2c, 0x1000),
        (0x30, 0x3000), // data
        (0x34, 0x1000),
        (0x38, NRO_BSS_SIZE as u32),
    ];
    for (offset, value) in header {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[0x1000..0x1000 + program.len()].copy_from_slice(program);
    bytes[0x2000..0x3000].fill(NRO_RO_BYTE);
    bytes[0x3000..0x4000].fill(NRO_DATA_BYTE);
    bytes
}

/// An uncompressed NSO with `program` (at most 4 KiB) as its text
/// segment, then a read-only page of `NRO_RO_BYTE` and a data page of
/// `NRO_DATA_BYTE`, and 0x1800 bytes of BSS. The layout is that of the
/// Switchbrew NSO page.
pub fn nso(program: &[u8]) -> Vec<u8> {
    assert!(
        program.len() <= 0x1000,
        "the program does not fit in a page"
    );
    let mut text = program.to_vec();
    text.resize(0x1000, 0);
    let segments = [text, vec![NRO_RO_BYTE; 0x1000], vec![NRO_DATA_BYTE; 0x1000]];
    let mut bytes = vec![0; 0x100];
    bytes[..4].copy_from_slice(b"NSO0");
    let put = |bytes: &mut Vec<u8>, offset: usize, value: u32| {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(&mut bytes, 0x3c, NRO_BSS_SIZE as u32);
    for (i, segment) in segments.iter().enumerate() {
        let file_offset = bytes.len() as u32;
        // File offset, memory offset and size; then the file size.
        put(&mut bytes, 0x10 + 0x10 * i, file_offset);
        put(&mut bytes, 0x14 + 0x10 * i, 0x1000 * i as u32);
        put(&mut bytes, 0x18 + 0x10 * i, 0x1000);
        put(&mut bytes, 0x60 + 4 * i, 0x1000);
        bytes.extend_from_slice(segment);
    }
    bytes
}

/// An NPDM for a 64-bit program with a 39-bit address space, whose main
/// thread has `priority`, `core` and a stack of `stack_size` bytes. The
/// "ACID" magic of the ACID block is at 0x300 for a Switch 2 program
/// (`switch_2`), and at 0x200 for a Switch 1 program. The layout is that
/// of the Switchbrew NPDM page.
pub fn npdm(switch_2: bool, priority: u8, core: u8, stack_size: u32) -> Vec<u8> {
    let keys = if switch_2 { 0x300 } else { 0x200 };
    let acid_size = keys + 0x40;
    let aci0 = 0x80 + acid_size;
    let mut bytes = vec![0; aci0 + 0x44];
    let put = |bytes: &mut Vec<u8>, offset: usize, value: u32| {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    bytes[..4].copy_from_slice(b"META");
    // Flags0: Is64BitInstruction, and AddressSpace64Bit39 (3) in bits 1-3.
    bytes[0xc] = 1 | 3 << 1;
    bytes[0xe] = priority;
    bytes[0xf] = core;
    put(&mut bytes, 0x1c, stack_size);
    put(&mut bytes, 0x70, aci0 as u32);
    put(&mut bytes, 0x74, 0x44);
    put(&mut bytes, 0x78, 0x80);
    put(&mut bytes, 0x7c, acid_size as u32);
    bytes[0x80 + keys..0x80 + keys + 4].copy_from_slice(b"ACID");
    bytes[aci0..aci0 + 4].copy_from_slice(b"ACI0");
    // The kernel capabilities after the ACI0 header: one ThreadInfo, with
    // the cores 0 to 5 and the priorities 28 to 59 (Switchbrew NPDM page).
    put(&mut bytes, aci0 + 0x30, 0x40);
    put(&mut bytes, aci0 + 0x34, 4);
    put(&mut bytes, aci0 + 0x40, NPDM_THREAD_INFO);
    bytes
}

/// The ThreadInfo kernel capability of `npdm`: the highest core (5) in
/// bits 24 to 31, the lowest core (0) in bits 16 to 23, the highest
/// priority (28) in bits 10 to 15, the lowest priority (59) in bits 4 to 9,
/// and 0b0111.
pub const NPDM_THREAD_INFO: u32 = 5 << 24 | 28 << 10 | 59 << 4 | 0b0111;

/// Loads the NRO `bytes` with `smac::loader` and `smac::process`, and runs
/// it on the cores of `smac::cores` with the HLE kernel, with `DEADLINE` as
/// the time limit. The kernel has the test service `AddOne`. Takes the
/// `one_vm` lock.
pub fn run_nro(bytes: &[u8]) -> Result<Run, Error> {
    run_nro_with_trace(bytes, Trace::default()).map(|(run, _)| run)
}

/// The test service "smac:t" that `run_nro` registers: command 0 (AddOne)
/// takes a u32 and gives it plus one. Command 2 (SharedMemory) gives a
/// copy handle to its shared memory: `TEST_SHARED_MEMORY_SIZE` bytes that
/// the process maps read-only, with `TEST_SHARED_MEMORY_TEXT` at the start.
/// Command 3 (Event) gives a copy handle to the event of the session, and
/// command 4 (Signal) signals it. Command 5 (Say) takes a u32 and adds
/// "smac:t says <u32>" to the debug output, and command 6 (Warn) writes
/// the warning "smac:t warns <u32>". Command 7 (WriteTransferMemory) takes
/// a u32 and a copy handle to transfer memory, and writes the u32 at the
/// start of the memory. Command 8 (WritableEvent) gives a copy handle to the
/// writable side of the event of the session. Command 9 (WriteMapped) takes
/// a u64 address and writes 4 bytes there through the mapping of the
/// service. Command 10 (KeepTransferMemory) takes a copy handle to transfer
/// memory and keeps the memory. It has no other command.
/// Command 11 (Wait) takes a u32 count of milliseconds, and waits for them
/// with `Context::defer` before it gives the u32 count of its calls, 2.
#[derive(Default)]
pub struct AddOne {
    event: Option<EventId>,
    /// The end of the wait of command 11, and the count of its calls.
    wait: Option<Instant>,
    wait_calls: u32,
}

pub const TEST_SHARED_MEMORY_SIZE: u64 = 0x8000;
pub const TEST_SHARED_MEMORY_TEXT: &str = "Hello from the shared memory of smac:t.";

impl AddOne {
    fn wait(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        self.wait_calls += 1;
        let milliseconds = u32::from_le_bytes(request.bytes::<4>(0).unwrap());
        let end = *self
            .wait
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(milliseconds.into()));
        if Instant::now() < end {
            context.defer(Deferral {
                until: Some(end),
                events: Vec::new(),
            })?;
            return Ok(Reply::default());
        }
        self.wait = None;
        Ok(Reply {
            data: std::mem::take(&mut self.wait_calls).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// The event of the session, which the first use creates.
    fn event_of(&mut self, context: &mut dyn Context) -> EventId {
        *self.event.get_or_insert_with(|| context.create_event())
    }

    fn event(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let event = self.event_of(context);
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    fn writable_event(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let event = self.event_of(context);
        Ok(Reply {
            copy_handles: vec![context.writable_event_handle(event)?],
            ..Reply::default()
        })
    }

    fn signal(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let event = self.event_of(context);
        context.signal_event(event);
        Ok(Reply::default())
    }

    fn shared_memory(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let contents = || format!("{TEST_SHARED_MEMORY_TEXT}\0").into_bytes();
        let handle = context.shared_memory(
            "smac:t",
            TEST_SHARED_MEMORY_SIZE,
            Permission::READ,
            &contents,
        )?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }

    fn say(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let input = request.bytes::<4>(0).map(u32::from_le_bytes).unwrap_or(0);
        context.debug_text(format!("smac:t says {input}"));
        Ok(Reply::default())
    }

    fn warn(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let input = request.bytes::<4>(0).map(u32::from_le_bytes).unwrap_or(0);
        context.warn(format!("smac:t warns {input}"));
        Ok(Reply::default())
    }

    fn write_transfer_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let input = request.bytes::<4>(0).unwrap_or_default();
        let handle = *request.copy_handles.first().ok_or_else(|| {
            Error::Unsupported("smac:t WriteTransferMemory with no copy handle".to_string())
        })?;
        context.write_transfer_memory(handle, 0, &input)?;
        Ok(Reply::default())
    }

    fn write_mapped(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let address = request.bytes::<8>(0).map(u64::from_le_bytes).unwrap_or(0);
        context.write_mapped(address, &[0x5a; 4])?;
        Ok(Reply::default())
    }

    fn keep_transfer_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let handle = *request.copy_handles.first().ok_or_else(|| {
            Error::Unsupported("smac:t KeepTransferMemory with no copy handle".to_string())
        })?;
        context.keep_transfer_memory(handle)?;
        Ok(Reply::default())
    }

    fn add_one(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let input = request.bytes::<4>(0).map(u32::from_le_bytes).unwrap_or(0);
        Ok(Reply {
            data: (input + 1).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

impl Service for AddOne {
    const NAME: &'static str = "smac:t";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "AddOne",
            handler: AddOne::add_one,
        },
        Command {
            id: 2,
            name: "SharedMemory",
            handler: AddOne::shared_memory,
        },
        Command {
            id: 3,
            name: "Event",
            handler: AddOne::event,
        },
        Command {
            id: 4,
            name: "Signal",
            handler: AddOne::signal,
        },
        Command {
            id: 5,
            name: "Say",
            handler: AddOne::say,
        },
        Command {
            id: 6,
            name: "Warn",
            handler: AddOne::warn,
        },
        Command {
            id: 7,
            name: "WriteTransferMemory",
            handler: AddOne::write_transfer_memory,
        },
        Command {
            id: 8,
            name: "WritableEvent",
            handler: AddOne::writable_event,
        },
        Command {
            id: 9,
            name: "WriteMapped",
            handler: AddOne::write_mapped,
        },
        Command {
            id: 10,
            name: "KeepTransferMemory",
            handler: AddOne::keep_transfer_memory,
        },
        Command {
            id: 11,
            name: "Wait",
            handler: AddOne::wait,
        },
    ];
}

/// Like `run_nro`, with the kernel trace `trace`. Gives the trace lines.
/// The process runs on the cores of `smac::cores`, with `DEADLINE` as the
/// time limit. The registers of the result are those of the thread that
/// ended the process, at its last SVC.
pub fn run_nro_with_trace(bytes: &[u8], trace: Trace) -> Result<(Run, Vec<String>), Error> {
    run_nro_with(bytes, trace, DEADLINE)
}

/// Like `run_nro_with_trace`, with the time limit `limit`.
pub fn run_nro_with(
    bytes: &[u8],
    trace: Trace,
    limit: Duration,
) -> Result<(Run, Vec<String>), Error> {
    let image = loader::nro_image(&Nro::parse(bytes).unwrap());
    run_image(&image, trace, limit)
}

/// Like `run_nro`, with `setup`, which can change the kernel before the
/// run.
pub fn run_nro_with_setup(
    bytes: &[u8],
    setup: impl FnOnce(&mut Kernel<&ProcessMemory<'_>>),
) -> Result<Run, Error> {
    let image = loader::nro_image(&Nro::parse(bytes).unwrap());
    run_image_with(&image, Trace::default(), DEADLINE, setup).map(|(run, _)| run)
}

/// Like `run_nro`, and gives the frames that the compositor shows.
pub fn run_nro_with_frames(bytes: &[u8]) -> Result<(Run, Vec<Frame>), Error> {
    let image = loader::nro_image(&Nro::parse(bytes).unwrap());
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&frames);
    let (run, _) = run_image_with(&image, Trace::default(), DEADLINE, move |kernel| {
        kernel
            .screen()
            .set_sink(move |frame| sink.lock().unwrap().push(frame));
    })?;
    let frames = std::mem::take(&mut *frames.lock().unwrap());
    Ok((run, frames))
}

/// Like `run_nro`, with events of a host input source, which the function
/// that `make` gives for the kernel hands to its input, for example the
/// controllers of hid. The program prints "ready" when it reads the input;
/// then each event goes to the controllers after the program printed one
/// more line, the line of the state of the event before it. So each state
/// reaches the program before the next, at any speed of the host.
pub fn run_nro_feeding<E: Send + 'static>(
    bytes: &[u8],
    events: Vec<E>,
    make: impl FnOnce(&mut Kernel<&ProcessMemory<'_>>) -> Box<dyn FnMut(E) + Send>,
) -> Result<Run, Error> {
    let image = loader::nro_image(&Nro::parse(bytes).unwrap());
    run_image_with(&image, Trace::default(), DEADLINE, move |kernel| {
        let (sender, lines) = mpsc::channel::<String>();
        kernel.set_debug_sink(move |text| {
            // The run can end before the feeder.
            let _ = sender.send(text.to_string());
        });
        let mut handle = make(kernel);
        thread::spawn(move || {
            if !lines.iter().any(|line| line == "ready") {
                return;
            }
            for event in events {
                handle(event);
                if lines.recv_timeout(DEADLINE).is_err() {
                    return;
                }
            }
        });
    })
    .map(|(run, _)| run)
}

/// Like `run_nro_feeding`, with key events of the host keyboard
/// (smac::keyboard) for player 1.
pub fn run_nro_with_keys(bytes: &[u8], events: &[KeyEvent]) -> Result<Run, Error> {
    run_nro_feeding(bytes, events.to_vec(), |kernel| {
        let mut keyboard = Keyboard::new(kernel.hid_input());
        Box::new(move |event: KeyEvent| keyboard.handle(&event))
    })
}

/// The name of the fake gamepad of `run_nro_with_gamepad`.
pub const FAKE_GAMEPAD: &str = "Fake Gamepad";

/// Like `run_nro_feeding`, with the events of a fake host gamepad, which is
/// the gamepad of player 1 with `mapping` (smac::gamepads). The gamepad has
/// the ID 1 and the name `FAKE_GAMEPAD`, and is there from the start.
pub fn run_nro_with_gamepad(
    bytes: &[u8],
    mapping: Mapping,
    events: &[GamepadEvent],
) -> Result<Run, Error> {
    run_nro_feeding(bytes, events.to_vec(), |kernel| {
        let mut gamepads = Gamepads::new(kernel.hid_input(), vec![GamepadPlayer::new(0, mapping)]);
        gamepads.handle(GamepadEvent::Added {
            id: 1,
            name: FAKE_GAMEPAD.into(),
        });
        Box::new(move |event| gamepads.handle(event))
    })
}

/// Like `run_nro`, for an ExeFS: the NSO `modules` in their load order and
/// the NPDM `npdm`.
pub fn run_exefs(modules: &[Vec<u8>], npdm: &[u8]) -> Result<Run, Error> {
    run_exefs_for(modules, npdm, DEADLINE)
}

/// Like `run_exefs`, with the time limit `limit`.
pub fn run_exefs_for(modules: &[Vec<u8>], npdm: &[u8], limit: Duration) -> Result<Run, Error> {
    let modules: Vec<Nso> = modules
        .iter()
        .map(|module| Nso::parse(module).unwrap())
        .collect();
    let image = loader::exefs_image(&modules, &Npdm::parse(npdm).unwrap());
    run_image(&image, Trace::default(), limit).map(|(run, _)| run)
}

/// Runs the process of `image` as `run_nro_with` does.
pub fn run_image(
    image: &loader::Image,
    trace: Trace,
    limit: Duration,
) -> Result<(Run, Vec<String>), Error> {
    run_image_with(image, trace, limit, |_| {})
}

/// Like `run_image` for `program`, with fsp-srv and the RomFS of the
/// program. The run has no data folder, so it has no save data.
pub fn run_program(
    program: &Program,
    trace: Trace,
    limit: Duration,
) -> Result<(Run, Vec<String>), Error> {
    let romfs = program
        .romfs
        .as_ref()
        .map(|tree| RomFs::from_tree(tree).unwrap());
    let saves = Saves::new(
        Err("the tests have no data folder".into()),
        program.program_id,
    );
    run_image_with(&program.image, trace, limit, |kernel| {
        fsp::register(kernel.registry_mut(), romfs, saves)
    })
}

/// Like `run_image`. `setup` prepares the kernel before the run, for
/// example with more services in its registry.
pub fn run_image_with(
    image: &loader::Image,
    trace: Trace,
    limit: Duration,
    setup: impl FnOnce(&mut Kernel<&ProcessMemory<'_>>),
) -> Result<(Run, Vec<String>), Error> {
    let _lock = one_vm();
    let vm = Vm::new()?;
    let process = Process::new(&vm, image)?;
    let mut kernel = Kernel::new(process.memory(), image.settings);
    kernel.registry_mut().register::<AddOne>();
    setup(&mut kernel);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    kernel.set_trace(trace, move |line| {
        sink.lock().unwrap().push(line.to_string())
    });
    let start = Instant::now();
    let (kernel, result) = cores::run(&process, kernel, Some(limit));
    let duration = start.elapsed();
    let registers = |context: &ThreadContext| Registers {
        x: context.x,
        pc: context.pc,
        cpsr: context.pstate,
    };
    let run = Run {
        result: result.map(|()| registers(kernel.exit_context().expect("the process exited"))),
        debug_output: kernel.debug_output().iter().cloned().collect(),
        warnings: kernel.warnings().iter().cloned().collect(),
        exited: kernel.exited(),
        svc_history: kernel.svc_history().iter().copied().collect(),
        duration,
    };
    drop(kernel);
    let lines = Arc::try_unwrap(lines).unwrap().into_inner().unwrap();
    Ok((run, lines))
}

/// Boots `program` in `RAM_SIZE` bytes of read, write and execute guest
/// memory at `LOAD_IPA`, in
/// EL1h with the MMU off, and runs it until `hvc #0`. Other host calls go to
/// `handler`. Returns the registers at the `hvc #0`. An exception that the
/// guest takes at EL1 goes to the vector table at `VECTORS_IPA`, and the run
/// ends with `Error::GuestException`. A guest that runs longer than
/// `DEADLINE` ends with `Error::UnexpectedExit` and `Exit::Canceled`. Takes
/// the `one_vm` lock.
pub fn run_guest(program: &[u8], handler: &mut impl HostCallHandler) -> Result<Registers, Error> {
    run(program, handler, Mode::MmuOff)
}

fn run(program: &[u8], handler: &mut impl HostCallHandler, mode: Mode) -> Result<Registers, Error> {
    let _lock = one_vm();
    let vm = Vm::new()?;
    let mut guest = boot(&vm, program, mode)?;
    execute(&mut guest.vcpu, handler)
}

/// The VM state of a run.
struct Guest<'vm> {
    ram: GuestMemory<'vm>,
    _vectors: GuestMemory<'vm>,
    tables: Option<PageTables>,
    table_memory: Option<GuestMemory<'vm>>,
    vcpu: Vcpu<'vm>,
}

fn boot<'vm>(vm: &'vm Vm, program: &[u8], mode: Mode) -> Result<Guest<'vm>, Error> {
    let permissions = Permissions::READ | Permissions::WRITE | Permissions::EXECUTE;
    let mut memory = GuestMemory::new(vm, LOAD_IPA, RAM_SIZE, permissions)?;
    memory.write(LOAD_IPA, program)?;
    let execute = Permissions::READ | Permissions::EXECUTE;
    let mut vector_memory = GuestMemory::new(vm, VECTORS_IPA, PAGE_SIZE, execute)?;
    vector_memory.write(VECTORS_IPA, &vectors::table())?;
    vector_memory.write(BOOT_VA, &boot::stub())?;
    let mut vcpu = Vcpu::new(vm)?;
    vcpu.set_reg(Reg::CPSR, CPSR_EL1H)?;
    vcpu.set_sys_reg(SysReg::VBAR_EL1, VECTORS_IPA)?;
    if mode == Mode::El0 {
        vcpu.set_reg(Reg::PC, BOOT_VA)?;
        vcpu.set_sys_reg(SysReg::ELR_EL1, CODE_VA)?;
        vcpu.set_sys_reg(SysReg::SPSR_EL1, boot::SPSR_EL0T)?;
        vcpu.set_reg(Reg::x(0), EL0_X0)?;
        vcpu.set_reg(Reg::x(1), EL0_X1)?;
        vcpu.set_sys_reg(SysReg::SP_EL0, EL0_SP)?;
        vcpu.set_sys_reg(SysReg::TPIDRRO_EL0, EL0_TPIDRRO)?;
    } else {
        vcpu.set_reg(Reg::PC, LOAD_IPA)?;
    }
    let (tables, table_memory) = if mode != Mode::MmuOff {
        assert!(
            program.len() <= 0x1000,
            "the program does not fit in the code page"
        );
        let tables = stage_1_tables(mode);
        let mut table_memory = GuestMemory::new(vm, TABLES_IPA, PAGE_SIZE, Permissions::READ)?;
        table_memory.write(TABLES_IPA, &tables.bytes())?;
        vcpu.set_sys_reg(SysReg::MAIR_EL1, mmu::MAIR_EL1)?;
        vcpu.set_sys_reg(SysReg::TCR_EL1, mmu::TCR_EL1)?;
        vcpu.set_sys_reg(SysReg::TTBR0_EL1, tables.root())?;
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, mmu::SCTLR_EL1)?;
        (Some(tables), Some(table_memory))
    } else {
        (None, None)
    };
    Ok(Guest {
        ram: memory,
        _vectors: vector_memory,
        tables,
        table_memory,
        vcpu,
    })
}

/// Runs the vCPU with the watchdog until the handler stops it or an error.
fn execute(vcpu: &mut Vcpu<'_>, handler: &mut impl HostCallHandler) -> Result<Registers, Error> {
    let canceler = vcpu.canceler();
    let (finished, wait_for_finish) = mpsc::channel::<()>();
    thread::scope(|scope| {
        // The closure owns the sender, so that a panic in the handler drops
        // it and the watchdog stops at once.
        let finished = finished;
        scope.spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = wait_for_finish.recv_timeout(DEADLINE) {
                canceler.cancel().unwrap();
            }
        });
        let result = run_until_stop(vcpu, &mut StopAtHvc0(handler));
        // The watchdog then stops waiting. If it already canceled the vCPU,
        // the vCPU is destroyed before it runs again.
        let _ = finished.send(());
        result
    })?;
    let mut x = [0; 31];
    for (n, value) in (0..).zip(x.iter_mut()) {
        *value = vcpu.reg(Reg::x(n))?;
    }
    Ok(Registers {
        x,
        pc: vcpu.reg(Reg::PC)?,
        cpsr: vcpu.reg(Reg::CPSR)?,
    })
}

/// Defines `fn $name() -> &'static [u8]`, which returns the machine code of
/// a guest program.
///
/// The program is AArch64 assembly, one line for each string. In this
/// syntax, `;` starts a comment. The Rust compiler assembles it with
/// `global_asm!` (LLVM's integrated assembler, which clang also uses) into
/// the section `__TEXT,__smac_guest` of the test binary. Rules:
///
/// - The guest runs a copy of the bytes at another address. The program
///   starts on a 4 KiB boundary and is loaded at a 4 KiB boundary, so `adr`,
///   `adrp` with `@PAGE` and `@PAGEOFF`, branches and literal loads give the
///   right address for labels in the program. A reference to anything
///   outside the program does not.
/// - Data that `.p2align 12` or less aligns in the program has the same
///   alignment in the guest. With the MMU off, all data accesses are Device
///   memory accesses, and an unaligned one is an alignment fault.
/// - `ldr xN, =value` works: the literal pool is at the end of the program.
///   But the assembler can reuse a literal with the same value from an
///   earlier program of the test binary, which is outside the program. Use
///   a value in `ldr xN, =value` in one program of a test binary only, or
///   use `movz` and `movk`.
/// - Bytes that a line puts in another section are not part of the program.
/// - Use numeric labels (`1:`, `1b`). A named label is a symbol of the test
///   binary, so its name must be unique there. All programs of a test binary
///   share the numeric labels, so a program must define each label it uses.
/// - Write `{{` and `}}` for `{` and `}`.
macro_rules! guest_program {
    ($name:ident, $($line:literal),* $(,)?) => {
        core::arch::global_asm!(concat!(
            // no_dead_strip keeps the code after a named label, which starts
            // a new linker atom that nothing else refers to.
            ".pushsection __TEXT,__smac_guest,regular,no_dead_strip\n",
            ".p2align 12\n",
            ".private_extern _smac_guest_", stringify!($name), "_start\n",
            ".private_extern _smac_guest_", stringify!($name), "_end\n",
            "_smac_guest_", stringify!($name), "_start:\n",
            $($line, "\n",)*
            // Back to the program section, if a line changed the section.
            ".section __TEXT,__smac_guest,regular,no_dead_strip\n",
            ".ltorg\n",
            "_smac_guest_", stringify!($name), "_end:\n",
            ".popsection\n",
        ));

        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!("smac_guest_", stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!("smac_guest_", stringify!($name), "_end")]
                static END: u8;
            }
            let start = &raw const START;
            let len = &raw const END as usize - start as usize;
            // SAFETY: the macro puts START and then END in __TEXT,__smac_guest,
            // around the bytes of the program. The section is read-only for
            // the life of the process.
            unsafe { std::slice::from_raw_parts(start, len) }
        }
    };
}

pub(crate) use guest_program;

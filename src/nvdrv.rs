// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! nvdrv, the service of the NVIDIA devices, with the devices that a libnx
//! framebuffer uses: /dev/nvmap, the memory objects that the GPU and the
//! display read, and /dev/nvhost-ctrl, which libnx opens for its fences
//! (nvidia/fence.c, nvFenceInit). Switch 2 programs also open
//! /dev/nvhost-ctrl-gpu, the control device of the GPU, /dev/nvhost-as-gpu,
//! the device of the GPU address spaces, /dev/nvhost-gpu, the device of the
//! GPU channels (Switchbrew NV_services), and /dev/nvhost-tsg-gpu, the
//! device of the time slice groups of channels of the Linux nvgpu driver,
//! through nvsrv.
//!
//! The commands and the ioctls are those that libnx sends (services/nv.c;
//! nvidia/ioctl/nvmap.c), and the values those of Ryujinx
//! (Services/Nv/INvDrvServices.cs; NvDrvServices/NvMap/NvMapDeviceFile.cs).
//! Each command gives an NvResult (Ryujinx Types/NvResult.cs) after its
//! output. A device or an ioctl that Smac does not implement stops the run
//! with an error that names it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::event::EventId;
use crate::gpu_vm::{AddressSpace, GpuMappings, SMALL_PAGE_SIZE};
use crate::gsv::Graphics;
use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::null_gpu::{self, GpuMemory};
use crate::service::{Command, Context, Registry, Service};
use crate::syncpoint::SyncPoints;

/// NvResult values of Ryujinx (Types/NvResult.cs).
pub const NV_SUCCESS: u32 = 0;
pub const NV_NOT_SUPPORTED: u32 = 2;
pub const NV_INVALID_PARAMETER: u32 = 4;
pub const NV_INSUFFICIENT_MEMORY: u32 = 6;
pub const NV_INVALID_VALUE: u32 = 11;
pub const NV_ALREADY_ALLOCATED: u32 = 13;

/// The page size of nvmap objects (Ryujinx MemoryManager.PageSize).
const PAGE_SIZE: u32 = 0x1000;

/// An nvmap object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvmapObject {
    pub size: u32,
    pub align: u32,
    pub kind: u8,
    /// The guest address of its memory, after Alloc.
    pub address: u64,
    pub allocated: bool,
    references: u32,
}

/// The step between the handles of nvmap objects: handles are 4, 8, 12
/// and on, and a handle is not used again (Ryujinx NvMapIdDictionary.Add).
const HANDLE_STEP: u32 = 4;

/// The nvmap objects of the process, by handle. The ID of an object is its
/// handle, as in Ryujinx (GetId and FromId). nvdrv and vi share them.
#[derive(Clone, Debug, Default)]
pub struct Nvmap {
    objects: Arc<Mutex<BTreeMap<u32, NvmapObject>>>,
    /// The last handle that Create gave.
    last_handle: Arc<AtomicU32>,
}

impl Nvmap {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<u32, NvmapObject>> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The object of `id`, if it exists.
    pub fn get(&self, id: u32) -> Option<NvmapObject> {
        self.lock().get(&id).copied()
    }

    fn next_handle(&self) -> u32 {
        self.last_handle.fetch_add(HANDLE_STEP, Ordering::Relaxed) + HANDLE_STEP
    }
}

/// The guest memory of the null GPU, through a service context: it reads
/// as the client and writes through the mapping of the service.
struct ContextMemory<'a>(&'a mut dyn Context);

impl GpuMemory for ContextMemory<'_> {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        self.0.read(address, bytes)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.0.write_mapped(address, bytes)
    }

    fn warn(&mut self, text: String) {
        self.0.warn(text);
    }

    fn uptime(&self) -> std::time::Duration {
        self.0.uptime()
    }
}

/// The commands that send an ioctl: Ioctl, Ioctl2 with a second input
/// buffer, and Ioctl3 with a second output buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IoctlKind {
    Ioctl,
    Ioctl2,
    Ioctl3,
}

/// A device that a session opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Device {
    Nvmap,
    NvhostCtrl,
    NvhostCtrlGpu,
    NvhostAsGpu,
    NvhostTsgGpu,
    NvhostGpu,
}

impl Device {
    fn path(self) -> &'static str {
        match self {
            Device::Nvmap => "/dev/nvmap",
            Device::NvhostCtrl => "/dev/nvhost-ctrl",
            Device::NvhostCtrlGpu => "/dev/nvhost-ctrl-gpu",
            Device::NvhostAsGpu => "/dev/nvhost-as-gpu",
            Device::NvhostTsgGpu => "/dev/nvhost-tsg-gpu",
            Device::NvhostGpu => "/dev/nvhost-gpu",
        }
    }
}

/// A session to nvdrv. Clones of the session share it.
pub struct NvDrv {
    nvmap: Nvmap,
    syncpoints: SyncPoints,
    /// The mappings of GPU addresses, through which the null GPU reads and
    /// writes memory.
    gpu_mappings: GpuMappings,
    /// The channels of the null GPU, by their sync points, which all
    /// sessions and the GPU task share.
    channels: null_gpu::Channels,
    /// The sync point of each file of /dev/nvhost-gpu, which Open
    /// allocates, as Eden does when it opens a channel (nvhost_gpu.cpp).
    channel_syncpoints: BTreeMap<u32, u32>,
    /// The channel files after ALLOC_GPFIFO_EX2.
    allocated_gpfifos: BTreeSet<u32>,
    /// The classes of the objects of each channel file (ALLOC_OBJ_CTX).
    channel_objects: BTreeMap<u32, BTreeSet<u32>>,
    /// The user data of each channel file (SET_USER_DATA).
    channel_user_data: BTreeMap<u32, u64>,
    devices: BTreeMap<u32, Device>,
    next_fd: u32,
    /// The events of QueryEvent, by file and event ID.
    events: BTreeMap<(u32, u32), EventId>,
    /// The address spaces of the files of /dev/nvhost-as-gpu, after
    /// INITIALIZE_EX.
    address_spaces: BTreeMap<u32, AddressSpace>,
    /// The runlists of the files of /dev/nvhost-gpu, after CHANNEL_OPEN.
    channel_runlists: BTreeMap<u32, i32>,
    /// The address space file of each channel file, after BIND_CHANNEL.
    channel_address_spaces: BTreeMap<u32, u32>,
    /// The time slice group file and the subcontext of each channel file,
    /// after BIND_CHANNEL_EX.
    channel_groups: BTreeMap<u32, (u32, u32)>,
}

/// Adds nvdrv to `registry`, with the nvmap objects and the sync points of
/// `graphics`.
pub fn register(registry: &mut Registry, graphics: &Graphics) {
    let graphics = graphics.clone();
    registry.register_with(move || session(&graphics));
}

/// A new nvdrv session with no open devices, with the nvmap objects and
/// the sync points of `graphics`.
pub fn session(graphics: &Graphics) -> NvDrv {
    NvDrv {
        nvmap: graphics.nvmap.clone(),
        syncpoints: graphics.syncpoints.clone(),
        gpu_mappings: graphics.gpu_mappings.clone(),
        channels: graphics.channels.clone(),
        channel_syncpoints: BTreeMap::new(),
        allocated_gpfifos: BTreeSet::new(),
        channel_objects: BTreeMap::new(),
        channel_user_data: BTreeMap::new(),
        devices: BTreeMap::new(),
        next_fd: 0,
        events: BTreeMap::new(),
        address_spaces: BTreeMap::new(),
        channel_runlists: BTreeMap::new(),
        channel_address_spaces: BTreeMap::new(),
        channel_groups: BTreeMap::new(),
    }
}

/// NVGPU_GPU_IOCTL_GET_CHARACTERISTICS of /dev/nvhost-ctrl-gpu (Switchbrew
/// NV_services), with the argument of Switch 2 programs: 0xE8 bytes, read
/// and write.
const GET_CHARACTERISTICS_3: u32 = 0xc0e8_4705;

/// The size of the GPU characteristics that Switch 2 programs ask for
/// (Lichii nvhost_ctrl_gpu.cpp, Nx2CharacteristicsSize; Switch 1 programs
/// ask for 0xA0 bytes).
const SWITCH_2_CHARACTERISTICS_SIZE: usize = 0xd0;

/// The size of the GPU characteristics in the layout of the Switch 1.
const CHARACTERISTICS_SIZE: usize = 0xa0;

/// The GPU characteristics of the Switch 2, in the layout of the Switch 1
/// with zeros after it, from Lichii (nvhost_ctrl_gpu.cpp,
/// GetCharacteristics3, ApplyNx2Characteristics and
/// ApplyNx2CharacteristicsTail), which calls its values best guesses. The
/// layout of the first 0xA0 bytes is that of Switchbrew NV_services and
/// Eden (nvhost_ctrl_gpu.h, IoctlGpuCharacteristics).
fn switch_2_characteristics() -> [u8; SWITCH_2_CHARACTERISTICS_SIZE] {
    let mut block = [0; SWITCH_2_CHARACTERISTICS_SIZE];
    let mut put = |offset: usize, bytes: &[u8]| {
        block[offset..offset + bytes.len()].copy_from_slice(bytes);
    };
    let u32s = [
        (0x00, 0x170),             // arch: Ampere
        (0x04, 0xe),               // impl: chip 0x17E
        (0x08, 0xa1),              // rev
        (0x0c, 1),                 // num_gpc
        (0x20, 6),                 // num_tpc_per_gpc
        (0x24, 0x20),              // bus_type
        (0x28, 0x20000),           // big_page_size
        (0x2c, 0x20000),           // compression_page_size
        (0x30, 0x1b),              // pde_coverage_bit_count
        (0x34, 0x30000),           // available_big_page_sizes
        (0x38, 1),                 // gpc_mask
        (0x3c, 0x808),             // sm_arch_sm_version
        (0x40, 0x808),             // sm_arch_spa_version
        (0x44, 0x80),              // sm_arch_warp_count
        (0x48, 0x28),              // gpu_va_bit_count
        (0x58, OBJECT_CLASSES[0]), // twod_class
        (0x5c, OBJECT_CLASSES[1]), // threed_class
        (0x60, OBJECT_CLASSES[2]), // compute_class
        (0x64, OBJECT_CLASSES[5]), // gpfifo_class
        (0x68, OBJECT_CLASSES[3]), // inline_to_memory_class
        (0x6c, OBJECT_CLASSES[4]), // dma_copy_class
        (0x84, 1),                 // max_gpc_count
        (0x88, 0x21d70),           // rop_l2_en_mask_0
        // The maximum subcontexts of a TSG, after the layout of the Switch 1.
        (0xb4, MAX_SUBCONTEXTS),
    ];
    for (offset, value) in u32s {
        put(offset, &u32::to_le_bytes(value));
    }
    put(0x10, &0x40000_u64.to_le_bytes()); // l2_cache_size
    // flags: those of the Switch 1 (0x55), TSG (bit 8), TSG subcontexts
    // (22), sync point addresses (26), mapping modify (34), remap (35) and
    // the engines (40 to 44).
    let flags: u64 = 0x55 | 1 << 8 | 1 << 22 | 1 << 26 | 1 << 34 | 1 << 35 | 0x1f << 40;
    put(0x50, &flags.to_le_bytes());
    // Nine s16 interface versions in the place of max_fbps_count to
    // max_tex_per_tpc.
    for offset in (0x70..=0x80).step_by(2) {
        put(offset, &0x40_i16.to_le_bytes());
    }
    // chipname: the value of Lichii, the bytes "ga01f" (its comment says
    // "ga10f").
    put(0x90, &0x66_3130_6167_u64.to_le_bytes());
    block
}

/// GetCharacteristics of /dev/nvhost-ctrl-gpu through Ioctl3. The argument
/// is the u64 size and the u64 address of the block of the client, then
/// the characteristics in the layout of the Switch 1; the second output
/// gets the block. Smac gives the Switch 2 values of Lichii, with a
/// warning, and the size 0xD0. It leaves the address of the client; Eden
/// writes 0xdeadbeef in its place and says the field is not used.
fn get_characteristics(
    context: &mut dyn Context,
    argument: &mut [u8],
    inline: &mut [u8],
) -> Result<u32, Error> {
    let size = u64::from_le_bytes(argument[0..8].try_into().unwrap());
    if size < SWITCH_2_CHARACTERISTICS_SIZE as u64 {
        return Err(Error::Unsupported(format!(
            "nvdrv GetCharacteristics of {size:#x} bytes, less than the {:#x} of Switch 2 \
             programs",
            SWITCH_2_CHARACTERISTICS_SIZE
        )));
    }
    context.warn(
        "nvdrv /dev/nvhost-ctrl-gpu GetCharacteristics: the Switch 2 GPU has no public \
         documentation; Smac gives the values of Lichii"
            .to_string(),
    );
    let block = switch_2_characteristics();
    argument[0..8].copy_from_slice(&(SWITCH_2_CHARACTERISTICS_SIZE as u64).to_le_bytes());
    argument[0x10..0x10 + CHARACTERISTICS_SIZE].copy_from_slice(&block[..CHARACTERISTICS_SIZE]);
    let length = inline.len().min(block.len());
    inline[..length].copy_from_slice(&block[..length]);
    Ok(NV_SUCCESS)
}

/// NVGPU_GPU_IOCTL_GET_TPC_MASKS of /dev/nvhost-ctrl-gpu (Switchbrew
/// NV_services): 0x18 bytes, read and write.
const GET_TPC_MASKS_3: u32 = 0xc018_4706;

/// The TPC mask that Eden and Lichii give: two TPCs, those of the Switch 1
/// (nvhost_ctrl_gpu.cpp, GetTPCMasks3).
const TPC_MASK: u32 = 3;

/// GetTpcMasks of /dev/nvhost-ctrl-gpu through Ioctl3. The argument is
/// the u32 size and the u64 address of the mask buffer of the client, then
/// the u32 mask (Eden nvhost_ctrl_gpu.h, IoctlGpuGetTpcMasksArgs). As Eden
/// and Lichii, Smac gives the mask 3 if the size is not 0, and the mask in
/// the first u32 of the second output. The mask of the Switch 2 GPU has no
/// public documentation, so it gives a warning.
fn get_tpc_masks(context: &mut dyn Context, argument: &mut [u8], inline: &mut [u8]) -> u32 {
    context.warn(
        "nvdrv /dev/nvhost-ctrl-gpu GetTpcMasks: the Switch 2 GPU has no public \
         documentation; Smac gives the mask of Eden and Lichii"
            .to_string(),
    );
    if argument[0..4] != [0; 4] {
        argument[0x10..0x14].copy_from_slice(&TPC_MASK.to_le_bytes());
    }
    if let Some(first) = inline.get_mut(0..4) {
        first.copy_from_slice(&argument[0x10..0x14]);
    }
    NV_SUCCESS
}

/// NVGPU_GPU_IOCTL_VSMS_MAPPING of /dev/nvhost-ctrl-gpu, as Lichii calls
/// it (nvhost_ctrl_gpu.cpp, Ioctl3): 8 bytes, read and write.
const VSMS_MAPPING_3: u32 = 0xc008_4713;

/// VsmsMapping through Ioctl3: the second output gets a pair of bytes for
/// each virtual SM, its GPC and its TPC; the argument stays as it is. Lichii
/// says that the program takes a pair left at its 0xc0c0 sentinel as a
/// failure, and gives GPC 0 and two SMs for each TPC (nvhost_ctrl_gpu.cpp).
/// Smac gives the same. The mapping of the Switch 2 GPU has no public
/// documentation, so it gives a warning.
fn vsms_mapping(context: &mut dyn Context, inline: &mut [u8]) -> Result<u32, Error> {
    if inline.len() < 2 {
        return Err(Error::Unsupported(format!(
            "nvdrv VsmsMapping with {} bytes of output, less than one pair",
            inline.len()
        )));
    }
    context.warn(
        "nvdrv /dev/nvhost-ctrl-gpu VsmsMapping: the Switch 2 GPU has no public \
         documentation; Smac gives the mapping of Lichii"
            .to_string(),
    );
    for (sm, pair) in inline.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        *pair = [0, (sm / 2) as u8];
    }
    Ok(NV_SUCCESS)
}

/// GET_ENGINE_INFO of /dev/nvhost-ctrl-gpu, as Lichii calls it
/// (nvhost_ctrl_gpu.cpp, Nx2GetEngineInfo): 0x10 bytes, read and write.
const GET_ENGINE_INFO_3: u32 = 0xc010_471f;

/// The engines that Lichii gives, each as u32 engine ID, u32 instance,
/// s32 runlist and u32 0: the graphics engine (ID 0) on runlist 0, and an
/// async copy engine (ID 2) on runlist 1.
const ENGINES: [[u32; 4]; 2] = [[0, 0, 0, 0], [2, 0, 1, 0]];

/// GetEngineInfo through Ioctl3. The argument is the u32 size of the
/// buffer of the client, a u32, and the u64 address of the buffer. As
/// Lichii, Smac writes the size that the engines need into the argument,
/// and the engines into the second output if the size of the client and
/// the second output hold them. The engines of the Switch 2 GPU have no
/// public documentation, so it gives a warning.
fn get_engine_info(context: &mut dyn Context, argument: &mut [u8], inline: &mut [u8]) -> u32 {
    gpu_warning(context, "GetEngineInfo", "Lichii");
    let engines: Vec<u8> = ENGINES
        .iter()
        .flatten()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let size = u32::from_le_bytes(argument[0..4].try_into().unwrap());
    if size as usize >= engines.len() && inline.len() >= engines.len() {
        inline[..engines.len()].copy_from_slice(&engines);
    }
    argument[0..4].copy_from_slice(&(engines.len() as u32).to_le_bytes());
    NV_SUCCESS
}

/// NVGPU_AS_IOCTL_INITIALIZE_EX of /dev/nvhost-as-gpu (Switchbrew
/// NV_services): 0x28 bytes, write.
const AS_INITIALIZE_EX: u32 = 0x4028_4109;

/// NVGPU_AS_IOCTL_BIND_CHANNEL of /dev/nvhost-as-gpu (Switchbrew
/// NV_services): a u32 file, write.
const AS_BIND_CHANNEL: u32 = 0x4004_4101;

/// NVGPU_TSG_IOCTL_BIND_CHANNEL_EX of /dev/nvhost-tsg-gpu (Switchbrew
/// NV_services, [S2]; Linux nvgpu nvgpu.h): 24 bytes, read and write.
const TSG_BIND_CHANNEL_EX: u32 = 0xc018_540b;

/// NVGPU_TSG_IOCTL_UNBIND_CHANNEL of /dev/nvhost-tsg-gpu (Switchbrew
/// NV_services): 4 bytes, read and write.
const TSG_UNBIND_CHANNEL: u32 = 0xc004_5402;

/// NVGPU_IOCTL_TSG_SET_TIMESLICE of /dev/nvhost-tsg-gpu ([S2] on
/// Switchbrew NV_services): 4 bytes, read and write.
const TSG_SET_TIMESLICE: u32 = 0xc004_5408;

/// The subcontexts of a time slice group: the value at 0xB4 of the GPU
/// characteristics.
const MAX_SUBCONTEXTS: u32 = 64;

/// NVGPU_IOCTL_CHANNEL_ALLOC_GPFIFO_EX2 of the channel devices (Switchbrew
/// NV_services): 32 bytes, read and write.
const ALLOC_GPFIFO_EX2: u32 = 0xc020_481a;

/// NVGPU_IOCTL_CHANNEL_SUBMIT_GPFIFO2 of the channel devices (Switchbrew
/// NV_services): 24 bytes, read and write, with the entries in the second
/// input of Ioctl2.
const SUBMIT_GPFIFO2: u32 = 0xc018_481b;

/// The size of a GPFIFO entry: two u32 (Linux nvgpu include/uapi/linux/
/// nvgpu.h, nvgpu_gpfifo).
const GPFIFO_ENTRY_SIZE: usize = 8;

/// The flags of SUBMIT_GPFIFO (Eden nvhost_gpu.h, IoctlSubmitGpfifo).
const SUBMIT_FENCE_WAIT: u32 = 1 << 0;
const SUBMIT_FENCE_INCREMENT: u32 = 1 << 1;
const SUBMIT_INCREMENT_VALUE: u32 = 1 << 8;

/// NVGPU_IOCTL_CHANNEL_ALLOC_OBJ_CTX of the channel devices (Switchbrew
/// NV_services): 16 bytes, read and write.
const ALLOC_OBJ_CTX: u32 = 0xc010_4809;

/// NVGPU_IOCTL_CHANNEL_SET_ERROR_NOTIFIER of the channel devices
/// (Switchbrew NV_services): 24 bytes, read and write.
const SET_ERROR_NOTIFIER: u32 = 0xc018_480c;

/// [S2] NVGPU_IOCTL_CHANNEL_SET_PREEMPTION_MODE of the channel devices
/// (Switchbrew NV_services): 8 bytes, read and write.
const SET_PREEMPTION_MODE: u32 = 0xc008_481f;

/// NVGPU_IOCTL_CHANNEL_ZCULL_BIND of the channel devices (Switchbrew
/// NV_services): 16 bytes, read and write.
const ZCULL_BIND: u32 = 0xc010_480b;

/// NVGPU_IOCTL_CHANNEL_SET_TIMEOUT of the channel devices (Switchbrew
/// NV_services): 4 bytes, write.
const SET_TIMEOUT: u32 = 0x4004_4803;

/// NVGPU_IOCTL_CHANNEL_SET_USER_DATA and GET_USER_DATA of the channel
/// devices (Switchbrew NV_services): 8 bytes, write and read.
const SET_USER_DATA: u32 = 0x4008_4714;
const GET_USER_DATA: u32 = 0x8008_4715;

/// The engine object classes of the GPU characteristics: 2D, 3D
/// (AMPERE_B), compute (AMPERE_COMPUTE_B), inline to memory, DMA copy
/// (AMPERE_DMA_COPY_B) and GPFIFO (AMPERE_CHANNEL_GPFIFO_A).
const OBJECT_CLASSES: [u32; 6] = [0x902d, 0xc797, 0xc7c0, 0xa140, 0xc7b5, 0xc56f];

/// [S2] NVGPU_IOCTL_CHANNEL_OPEN of the channel devices (Switchbrew
/// NV_services): an s32 runlist, write.
const CHANNEL_OPEN: u32 = 0x4004_4820;

/// NVGPU_AS_IOCTL_GET_VA_REGIONS of /dev/nvhost-as-gpu (Switchbrew
/// NV_services): 0x40 bytes, read and write.
const AS_GET_VA_REGIONS: u32 = 0xc040_4108;

/// The size of a region of GET_VA_REGIONS.
const VA_REGION_SIZE: usize = 0x18;

/// The sync point shim ioctl of /dev/nvhost-as-gpu that Switch 2 programs
/// send (Lichii nvhost_as_gpu.cpp, Nx2GetSyncpointShimInfo): 0x10 bytes,
/// read.
const AS_GET_SYNCPOINT_SHIM: u32 = 0x8010_410b;

/// The number of sync points of the shim: Lichii's NumShimSyncpoints
/// (video_core/memory_manager.h), the sync points of its host1x.
const SHIM_SYNCPOINTS: u32 = 192;

/// NVGPU_GPU_IOCTL_ZCULL_GET_CTX_SIZE of /dev/nvhost-ctrl-gpu (Switchbrew
/// NV_services): gives a u32 size.
const ZCULL_GET_CTX_SIZE: u32 = 0x8004_4701;

/// The size of the zcull context that Eden and Lichii give
/// (nvhost_ctrl_gpu.cpp, ZCullGetCtxSize).
const ZCULL_CTX_SIZE: u32 = 1;

/// NVGPU_GPU_IOCTL_ZBC_SET_TABLE of /dev/nvhost-ctrl-gpu (Switchbrew
/// NV_services): 0x2c bytes, write.
const ZBC_SET_TABLE: u32 = 0x402c_4703;

/// NVGPU_GPU_IOCTL_ZCULL_GET_INFO of /dev/nvhost-ctrl-gpu (Switchbrew
/// NV_services): gives ten u32.
const ZCULL_GET_INFO: u32 = 0x8028_4702;

/// The zcull information that Eden and Lichii give, in the order of
/// IoctlNvgpuGpuZcullGetInfoArgs (nvhost_ctrl_gpu.h and .cpp,
/// ZCullGetInfo): the width and height alignments in pixels, the pixel
/// squares by aliquots, the aliquot total, the region byte multiplier, the
/// region and subregion header sizes, the subregion width and height
/// alignments in pixels, and the subregion count.
const ZCULL_INFO: [u32; 10] = [0x20, 0x20, 0x400, 0x800, 0x20, 0x20, 0xc0, 0x20, 0x40, 0x10];

/// Writes the warning for `ioctl` of /dev/nvhost-ctrl-gpu, whose values
/// for the Switch 2 GPU have no public documentation and come from
/// `source`.
fn gpu_warning(context: &mut dyn Context, ioctl: &str, source: &str) {
    context.warn(format!(
        "nvdrv /dev/nvhost-ctrl-gpu {ioctl}: the Switch 2 GPU has no public documentation; \
         Smac gives the values of {source}"
    ));
}

/// A reply with `values` (u32 each) as its output.
fn reply(values: &[u32]) -> Reply {
    Reply {
        data: values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect(),
        ..Reply::default()
    }
}

fn input_error(command: &str, request: &Request) -> Error {
    Error::Unsupported(format!(
        "nvdrv {command} with {} bytes of input",
        request.data.len()
    ))
}

/// The u32 at `offset` of the input of `command`.
fn input_u32(command: &str, request: &Request, offset: usize) -> Result<u32, Error> {
    request
        .bytes::<4>(offset)
        .map(u32::from_le_bytes)
        .ok_or_else(|| input_error(command, request))
}

/// The parts of an ioctl number (libnx nvidia/ioctl.h): the number in bits
/// 0 to 7, the type in 8 to 15, the size of the argument in 16 to 29, and
/// the direction in 30 and 31: write (1), the argument goes to the driver,
/// and read (2), it comes back.
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

fn ioctl_size(request: u32) -> usize {
    (request >> 16 & 0x3fff) as usize
}

fn ioctl_direction(request: u32) -> u32 {
    request >> 30
}

impl NvDrv {
    /// Open: takes the path of a device in a send buffer, and gives a file
    /// descriptor and an NvResult.
    fn open(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let buffer = request
            .sends
            .first()
            .ok_or_else(|| Error::Unsupported("nvdrv Open without a send buffer".into()))?;
        let mut bytes = vec![0; buffer.size as usize];
        context.read(buffer.address, &mut bytes)?;
        let end = bytes
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(bytes.len());
        let path = String::from_utf8_lossy(&bytes[..end]).into_owned();
        let device = match path.as_str() {
            "/dev/nvmap" => Device::Nvmap,
            "/dev/nvhost-ctrl" => Device::NvhostCtrl,
            "/dev/nvhost-ctrl-gpu" => Device::NvhostCtrlGpu,
            "/dev/nvhost-as-gpu" => Device::NvhostAsGpu,
            "/dev/nvhost-tsg-gpu" => Device::NvhostTsgGpu,
            "/dev/nvhost-gpu" => Device::NvhostGpu,
            _ => return Err(Error::Unimplemented(format!("nvdrv device {path}"))),
        };
        let fd = self.next_fd;
        if device == Device::NvhostGpu {
            let syncpoint = self.syncpoints.allocate().ok_or_else(|| {
                Error::Unsupported("nvdrv Open of a channel with no free sync point".to_string())
            })?;
            self.channel_syncpoints.insert(fd, syncpoint);
        }
        self.next_fd += 1;
        self.devices.insert(fd, device);
        Ok(reply(&[fd, NV_SUCCESS]))
    }

    /// Ioctl: takes a file descriptor and an ioctl number, and the argument
    /// in an auto-select input buffer; gives an NvResult, and the argument
    /// in an auto-select output buffer.
    fn ioctl(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        self.ioctl_with(context, request, IoctlKind::Ioctl)
    }

    /// Ioctl2 (11, [3.0.0+], Switchbrew NV_services): Ioctl with a second
    /// auto-select input buffer (Eden nvdrv_interface.cpp, Ioctl2).
    fn ioctl2(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        self.ioctl_with(context, request, IoctlKind::Ioctl2)
    }

    /// Ioctl3 (12, [3.0.0+], Switchbrew NV_services): Ioctl with a second
    /// auto-select output buffer, which the ioctl also fills (Eden
    /// nvdrv_interface.cpp, Ioctl3).
    fn ioctl3(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        self.ioctl_with(context, request, IoctlKind::Ioctl3)
    }

    /// Ioctl, Ioctl2 or Ioctl3.
    fn ioctl_with(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
        kind: IoctlKind,
    ) -> Result<Reply, Error> {
        let command = match kind {
            IoctlKind::Ioctl => "Ioctl",
            IoctlKind::Ioctl2 => "Ioctl2",
            IoctlKind::Ioctl3 => "Ioctl3",
        };
        let fd = input_u32(command, request, 0)?;
        let number = input_u32(command, request, 4)?;
        let device = *self.devices.get(&fd).ok_or_else(|| {
            Error::Unsupported(format!(
                "nvdrv {command} on the file {fd}, which is not open"
            ))
        })?;
        let size = ioctl_size(number);
        let direction = ioctl_direction(number);
        let mut argument = vec![0; size];
        if direction & IOC_WRITE != 0 {
            let buffer = auto_select(&request.sends, &request.pointers, 0)
                .filter(|buffer| buffer.size >= size as u64)
                .ok_or_else(|| {
                    Error::Unsupported(format!("nvdrv Ioctl {number:#x} without its input"))
                })?;
            context.read(buffer.address, &mut argument)?;
        }
        // The second output buffer of Ioctl3, and its bytes.
        let inline = if kind == IoctlKind::Ioctl3 {
            let buffer =
                auto_select(&request.receives, &request.receive_list, 1).ok_or_else(|| {
                    Error::Unsupported(format!(
                        "nvdrv Ioctl3 {number:#x} without its second output"
                    ))
                })?;
            Some((buffer, vec![0; buffer.size as usize]))
        } else {
            None
        };
        // The second input buffer of Ioctl2, and its bytes.
        let inline_input = if kind == IoctlKind::Ioctl2 {
            let buffer = auto_select(&request.sends, &request.pointers, 1).ok_or_else(|| {
                Error::Unsupported(format!("nvdrv Ioctl2 {number:#x} without its second input"))
            })?;
            let mut bytes = vec![0; buffer.size as usize];
            context.read(buffer.address, &mut bytes)?;
            Some(bytes)
        } else {
            None
        };
        let unimplemented = || {
            Err(Error::Unimplemented(format!(
                "nvdrv {} ioctl {number:#x}{}",
                device.path(),
                match kind {
                    IoctlKind::Ioctl => "",
                    IoctlKind::Ioctl2 => " through Ioctl2",
                    IoctlKind::Ioctl3 => " through Ioctl3",
                }
            )))
        };
        let mut inline = inline;
        let result = if let Some(input) = &inline_input {
            match device {
                Device::NvhostGpu if number == SUBMIT_GPFIFO2 => {
                    self.submit_gpfifo(context, fd, &mut argument, input)?
                }
                _ => return unimplemented(),
            }
        } else {
            match (device, inline.as_mut()) {
                (Device::Nvmap, None) => self.nvmap_ioctl(number, &mut argument)?,
                (Device::NvhostCtrlGpu, Some((_, bytes))) if number == GET_CHARACTERISTICS_3 => {
                    get_characteristics(context, &mut argument, bytes)?
                }
                (Device::NvhostCtrlGpu, Some((_, bytes))) if number == GET_TPC_MASKS_3 => {
                    get_tpc_masks(context, &mut argument, bytes)
                }
                (Device::NvhostCtrlGpu, Some((_, bytes))) if number == VSMS_MAPPING_3 => {
                    vsms_mapping(context, bytes)?
                }
                (Device::NvhostCtrlGpu, Some((_, bytes))) if number == GET_ENGINE_INFO_3 => {
                    get_engine_info(context, &mut argument, bytes)
                }
                (Device::NvhostAsGpu, None) if number == AS_INITIALIZE_EX => {
                    self.initialize_address_space(fd, &argument)?
                }
                (Device::NvhostGpu, None) if number == CHANNEL_OPEN => {
                    self.open_channel(fd, &argument)?
                }
                (Device::NvhostGpu, None) if number == ALLOC_GPFIFO_EX2 => {
                    self.allocate_gpfifo(fd, &mut argument)
                }
                (Device::NvhostGpu, None) if number == ALLOC_OBJ_CTX => {
                    self.allocate_object(fd, &mut argument)?
                }
                // SET_ERROR_NOTIFIER: a u64 offset, a u64 size and the u32 nvmap
                // handle of memory where the GPU writes the errors of the
                // channel (Eden nvhost_gpu.h, IoctlSetErrorNotifier). The GPU of
                // Smac makes no errors, so it does not keep the memory; Eden
                // also only gives success.
                (Device::NvhostGpu, None) if number == SET_ERROR_NOTIFIER => NV_SUCCESS,
                // SET_TIMEOUT: the u32 time after which the work of the channel
                // fails. The work of the GPU of Smac completes at once, so it
                // never fails; Eden also only gives success (nvhost_gpu.cpp,
                // ChannelSetTimeout).
                (Device::NvhostGpu, None) if number == SET_TIMEOUT => NV_SUCCESS,
                // [S2] SET_PREEMPTION_MODE: the u32 preemption modes of the
                // graphics and the compute work of the channel. The GPU of Smac
                // does not preempt work, so the modes change nothing.
                (Device::NvhostGpu, None) if number == SET_PREEMPTION_MODE => NV_SUCCESS,
                // ZCULL_BIND: the u64 GPU address and the u32 mode of the zcull
                // buffer of the channel (Eden nvhost_gpu.h, IoctlZCullBind).
                // The GPU of Smac draws nothing, so it does not use zcull; Eden
                // keeps the values and gives success.
                (Device::NvhostGpu, None) if number == ZCULL_BIND => NV_SUCCESS,
                // SET_USER_DATA and GET_USER_DATA: a u64 that the channel keeps
                // for the program, 0 at first, as in Eden (nvhost_gpu.cpp,
                // SetClientData and GetClientData).
                (Device::NvhostGpu, None) if number == SET_USER_DATA => {
                    let data = u64::from_le_bytes(argument[0..8].try_into().unwrap());
                    self.channel_user_data.insert(fd, data);
                    NV_SUCCESS
                }
                (Device::NvhostGpu, None) if number == GET_USER_DATA => {
                    let data = self.channel_user_data.get(&fd).copied().unwrap_or(0);
                    argument.copy_from_slice(&data.to_le_bytes());
                    NV_SUCCESS
                }
                (Device::NvhostTsgGpu, None) if number == TSG_BIND_CHANNEL_EX => {
                    self.bind_channel_to_group(fd, &argument)?
                }
                (Device::NvhostTsgGpu, None) if number == TSG_UNBIND_CHANNEL => {
                    self.unbind_channel_from_group(fd, &argument)?
                }
                // [S2] SET_TIMESLICE: the u32 time slice of the group. The work
                // of the GPU of Smac completes at once, so time slices change
                // nothing.
                (Device::NvhostTsgGpu, None) if number == TSG_SET_TIMESLICE => NV_SUCCESS,
                (Device::NvhostAsGpu, None) if number == AS_BIND_CHANNEL => {
                    self.bind_channel(fd, &argument)?
                }
                (Device::NvhostAsGpu, None) if number == AS_GET_SYNCPOINT_SHIM => {
                    self.syncpoint_shim(context, fd, &mut argument)?
                }
                (Device::NvhostAsGpu, None) if number == AS_GET_VA_REGIONS => {
                    self.va_regions(fd, &mut argument, &mut [])
                }
                (Device::NvhostAsGpu, Some((_, bytes))) if number == AS_GET_VA_REGIONS => {
                    self.va_regions(fd, &mut argument, bytes)
                }
                (Device::NvhostCtrlGpu, None) if number == ZCULL_GET_CTX_SIZE => {
                    gpu_warning(context, "ZcullGetCtxSize", "Eden and Lichii");
                    argument.copy_from_slice(&ZCULL_CTX_SIZE.to_le_bytes());
                    NV_SUCCESS
                }
                // ZBC_SET_TABLE: an entry of the zero bandwidth clear table of
                // the GPU: four color words, four L2 color words, a depth, a
                // format and a type (Eden nvhost_ctrl_gpu.h, IoctlZbcSetTable).
                // Eden gives BadParameter for a type above 2 (1 color, 2
                // depth), and keeps the entry for the clears of the GPU and for
                // ZBC_QUERY_TABLE (nvhost_ctrl_gpu.cpp, ZBCSetTable). The null
                // GPU does no clears, so Smac checks the type and keeps no
                // table; ZBC_QUERY_TABLE gives an error.
                (Device::NvhostCtrlGpu, None) if number == ZBC_SET_TABLE => {
                    let kind = u32::from_le_bytes(argument[0x28..0x2c].try_into().unwrap());
                    if kind > 2 {
                        NV_INVALID_PARAMETER
                    } else {
                        NV_SUCCESS
                    }
                }
                (Device::NvhostCtrlGpu, None) if number == ZCULL_GET_INFO => {
                    gpu_warning(context, "ZcullGetInfo", "Eden and Lichii");
                    let info = ZCULL_INFO.iter().flat_map(|value| value.to_le_bytes());
                    argument.copy_from_slice(&info.collect::<Vec<u8>>());
                    NV_SUCCESS
                }
                _ => return unimplemented(),
            }
        };
        if let Some((buffer, bytes)) = inline.filter(|_| direction & IOC_READ != 0) {
            context.write(buffer.address, &bytes)?;
        }
        if direction & IOC_READ != 0 {
            let buffer = auto_select(&request.receives, &request.receive_list, 0)
                .filter(|buffer| buffer.size >= size as u64)
                .ok_or_else(|| {
                    Error::Unsupported(format!("nvdrv Ioctl {number:#x} without its output"))
                })?;
            context.write(buffer.address, &argument)?;
        }
        Ok(reply(&[result]))
    }

    /// INITIALIZE_EX of /dev/nvhost-as-gpu: u32 flags, an s32 file, the
    /// u32 big page size, a u32, and the u64 start, end and split of the
    /// range (Eden nvhost_as_gpu.h, IoctlAllocAsEx). Gives the NvResult
    /// BadValue for a big page size that Eden rejects. A second call on a
    /// file gives an error, as Eden asserts.
    fn initialize_address_space(&mut self, fd: u32, argument: &[u8]) -> Result<u32, Error> {
        let u32_at =
            |offset: usize| u32::from_le_bytes(argument[offset..offset + 4].try_into().unwrap());
        let u64_at =
            |offset: usize| u64::from_le_bytes(argument[offset..offset + 8].try_into().unwrap());
        if self.address_spaces.contains_key(&fd) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-as-gpu INITIALIZE_EX a second time on the file {fd}"
            )));
        }
        let Some(space) = AddressSpace::new(u32_at(8), u64_at(16), u64_at(24), u64_at(32)) else {
            return Ok(NV_INVALID_VALUE);
        };
        self.address_spaces.insert(fd, space);
        Ok(NV_SUCCESS)
    }

    /// BIND_CHANNEL_EX of the time slice group `fd`: the s32 file of a
    /// channel, the u32 subcontext (VEID) of the channel and 16 reserved
    /// bytes (Linux nvgpu include/uapi/linux/nvgpu.h,
    /// nvgpu_tsg_bind_channel_ex_args). The argument stays as it is. Smac
    /// gives an error for a file that is not a channel, a channel in a
    /// group, and a subcontext that is not below the 64 of the GPU
    /// characteristics.
    fn bind_channel_to_group(&mut self, fd: u32, argument: &[u8]) -> Result<u32, Error> {
        let channel = u32::from_le_bytes(argument[0..4].try_into().unwrap());
        let subcontext = u32::from_le_bytes(argument[4..8].try_into().unwrap());
        if self.devices.get(&channel) != Some(&Device::NvhostGpu) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-tsg-gpu BIND_CHANNEL_EX of the file {channel}, which is not \
                 a channel"
            )));
        }
        if subcontext >= MAX_SUBCONTEXTS {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-tsg-gpu BIND_CHANNEL_EX with the subcontext {subcontext}, \
                 not below {MAX_SUBCONTEXTS}"
            )));
        }
        if self.channel_groups.contains_key(&channel) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-tsg-gpu BIND_CHANNEL_EX of the channel {channel}, which is \
                 in a group"
            )));
        }
        self.channel_groups.insert(channel, (fd, subcontext));
        Ok(NV_SUCCESS)
    }

    /// UNBIND_CHANNEL of the time slice group `fd`: the s32 file of a
    /// channel, which leaves the group (Switchbrew NV_services). The
    /// argument stays as it is. Smac gives an error for a channel that is
    /// not in the group.
    fn unbind_channel_from_group(&mut self, fd: u32, argument: &[u8]) -> Result<u32, Error> {
        let channel = u32::from_le_bytes(argument[0..4].try_into().unwrap());
        if self.channel_groups.get(&channel).map(|&(group, _)| group) != Some(fd) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-tsg-gpu UNBIND_CHANNEL of the file {channel}, which is not a \
                 channel of the group {fd}"
            )));
        }
        self.channel_groups.remove(&channel);
        Ok(NV_SUCCESS)
    }

    /// ALLOC_GPFIFO_EX2 of the channel `fd`: the u32 number of entries,
    /// the u32 number of jobs, u32 flags, the fence that the call gives (a
    /// u32 sync point ID and a u32 value) and three reserved u32 (Eden
    /// nvhost_gpu.h, IoctlAllocGpfifoEx). As Eden, Smac gives the fence of
    /// the sync point of the channel, or the NvResult AlreadyAllocated for
    /// a second call (nvhost_gpu.cpp, AllocGPFIFOEx2).
    fn allocate_gpfifo(&mut self, fd: u32, argument: &mut [u8]) -> u32 {
        if !self.allocated_gpfifos.insert(fd) {
            return NV_ALREADY_ALLOCATED;
        }
        let (id, value) = self.syncpoints.fence(self.channel_syncpoints[&fd]);
        argument[12..16].copy_from_slice(&id.to_le_bytes());
        argument[16..20].copy_from_slice(&value.to_le_bytes());
        NV_SUCCESS
    }

    /// SUBMIT_GPFIFO2 of the channel `fd` through Ioctl2: a u64 address
    /// that Ioctl2 does not use, the u32 number of GPFIFO entries, u32 flags
    /// and a fence of a u32 sync point ID and a u32 value (Eden
    /// nvhost_gpu.h, IoctlSubmitGpfifo), and the entries, 8 bytes each, in
    /// the second input. The fence rules are those of Eden (nvhost_gpu.cpp,
    /// SubmitGPFIFOImpl): with FENCE_WAIT (bit 0) the work waits for the
    /// fence, and INCREMENT_VALUE (bit 8) with it gives the NvResult
    /// InvalidParameter; the fence becomes the sync point of the channel,
    /// whose maximum grows by 2 for FENCE_INCREMENT (bit 1) and by the value
    /// of the fence for INCREMENT_VALUE; the flags become 0.
    ///
    /// The null GPU runs the entries for their semaphores (null_gpu.rs,
    /// Channel). The work waits for the fence first, and the sync point of
    /// the channel grows when the work is done. A wait for a sync point
    /// that no channel has gives an error.
    fn submit_gpfifo(
        &mut self,
        context: &mut dyn Context,
        fd: u32,
        argument: &mut [u8],
        entries: &[u8],
    ) -> Result<u32, Error> {
        let u32_at = |argument: &[u8], offset: usize| {
            u32::from_le_bytes(argument[offset..offset + 4].try_into().unwrap())
        };
        let count = u32_at(argument, 8) as usize;
        let flags = u32_at(argument, 12);
        let (fence_id, fence_value) = (u32_at(argument, 16), u32_at(argument, 20));
        if entries.len() < count * GPFIFO_ENTRY_SIZE {
            return Err(Error::Unsupported(format!(
                "nvdrv SUBMIT_GPFIFO2 of {count} entries with {} bytes of entries",
                entries.len()
            )));
        }
        if flags & SUBMIT_FENCE_WAIT != 0 {
            if flags & SUBMIT_INCREMENT_VALUE != 0 {
                return Ok(NV_INVALID_PARAMETER);
            }
            if !self.syncpoints.is_allocated(fence_id) {
                return Err(Error::Unsupported(format!(
                    "nvdrv SUBMIT_GPFIFO2 that waits for the sync point {fence_id}, which no \
                     channel has"
                )));
            }
        }
        let syncpoint = self.channel_syncpoints[&fd];
        let mut increment = 0;
        if flags & SUBMIT_FENCE_INCREMENT != 0 {
            increment += 2;
        }
        if flags & SUBMIT_INCREMENT_VALUE != 0 {
            increment += fence_value;
        }
        self.channels.with(syncpoint, |channel| {
            if flags & SUBMIT_FENCE_WAIT != 0 {
                channel.queue_wait(fence_id, fence_value);
            }
            channel.queue_entries(&entries[..count * GPFIFO_ENTRY_SIZE])?;
            channel.queue_increment(syncpoint, increment);
            Ok::<(), Error>(())
        })?;
        let value = self.syncpoints.submit(syncpoint, increment);
        self.channels.pump_all(
            &self.gpu_mappings,
            &mut ContextMemory(context),
            &self.syncpoints,
        )?;
        argument[12..16].fill(0);
        argument[16..20].copy_from_slice(&syncpoint.to_le_bytes());
        argument[20..24].copy_from_slice(&value.to_le_bytes());
        Ok(NV_SUCCESS)
    }

    /// ALLOC_OBJ_CTX of the channel `fd`: the u32 class of an engine
    /// object, u32 flags and a u64 object ID (Switchbrew NV_services). As
    /// Eden (nvhost_gpu.cpp, AllocateObjectContext), a channel has one
    /// object of each class: a second gives the NvResult AlreadyAllocated,
    /// an unknown class InvalidParameter, and flags become 0. The classes
    /// are those of the GPU characteristics. Lichii also takes class 0,
    /// whose meaning it does not know, and gives it an engine; Smac gives
    /// an error for it.
    fn allocate_object(&mut self, fd: u32, argument: &mut [u8]) -> Result<u32, Error> {
        let class = u32::from_le_bytes(argument[0..4].try_into().unwrap());
        if class == 0 {
            return Err(Error::Unsupported(
                "nvdrv /dev/nvhost-gpu ALLOC_OBJ_CTX of class 0".to_string(),
            ));
        }
        if !OBJECT_CLASSES.contains(&class) {
            return Ok(NV_INVALID_PARAMETER);
        }
        if !self.channel_objects.entry(fd).or_default().insert(class) {
            return Ok(NV_ALREADY_ALLOCATED);
        }
        argument[4..8].fill(0);
        Ok(NV_SUCCESS)
    }

    /// CHANNEL_OPEN of the channel `fd`: the s32 runlist of the channel.
    /// Smac accepts the runlists of the engines of GetEngineInfo, and gives
    /// an error for other runlists and for a second CHANNEL_OPEN.
    fn open_channel(&mut self, fd: u32, argument: &[u8]) -> Result<u32, Error> {
        let runlist = i32::from_le_bytes(argument[0..4].try_into().unwrap());
        if !ENGINES.iter().any(|engine| engine[2] as i32 == runlist) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-gpu CHANNEL_OPEN with the runlist {runlist}, \
                 which no engine has"
            )));
        }
        if self.channel_runlists.insert(fd, runlist).is_some() {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-gpu CHANNEL_OPEN a second time on the file {fd}"
            )));
        }
        Ok(NV_SUCCESS)
    }

    /// BIND_CHANNEL of the address space `fd`: the u32 file of a channel,
    /// which then uses the address space (Eden nvhost_as_gpu.cpp,
    /// BindChannel). Smac gives an error for a file that is not a channel,
    /// and for an address space without INITIALIZE_EX.
    fn bind_channel(&mut self, fd: u32, argument: &[u8]) -> Result<u32, Error> {
        let channel = u32::from_le_bytes(argument[0..4].try_into().unwrap());
        if self.devices.get(&channel) != Some(&Device::NvhostGpu) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-as-gpu BIND_CHANNEL of the file {channel}, which is not a \
                 channel"
            )));
        }
        if !self.address_spaces.contains_key(&fd) {
            return Err(Error::Unsupported(format!(
                "nvdrv /dev/nvhost-as-gpu BIND_CHANNEL on the file {fd}, which has no address \
                 space"
            )));
        }
        self.channel_address_spaces.insert(channel, fd);
        Ok(NV_SUCCESS)
    }

    /// The sync point shim of the address space of `fd` (Lichii
    /// nvhost_as_gpu.cpp, Nx2GetSyncpointShimInfo): a page of GPU addresses
    /// whose u32 at the ID of a sync point times 4 reads as the value of the
    /// sync point; the program waits for sync points on the GPU through it.
    /// The argument gets the u64 address of the page, the u32 stride 4 and
    /// the u32 count 192. Lichii puts the page at the last page of the
    /// address space; Smac gives the same address, with a warning.
    /// A file without an address space gives the NvResult NotSupported, as
    /// Lichii gives.
    fn syncpoint_shim(
        &mut self,
        context: &mut dyn Context,
        fd: u32,
        argument: &mut [u8],
    ) -> Result<u32, Error> {
        let Some(space) = self.address_spaces.get(&fd) else {
            return Ok(NV_NOT_SUPPORTED);
        };
        let page = space.end.checked_sub(SMALL_PAGE_SIZE).ok_or_else(|| {
            Error::Unsupported(format!(
                "nvdrv sync point shim of an address space that ends at {:#x}, below one page",
                space.end
            ))
        })?;
        context.warn(
            "nvdrv /dev/nvhost-as-gpu sync point shim (0x8010410b) has no public \
             documentation; Smac gives the place of Lichii"
                .to_string(),
        );
        argument[0..8].copy_from_slice(&page.to_le_bytes());
        argument[8..12].copy_from_slice(&4_u32.to_le_bytes());
        argument[12..16].copy_from_slice(&SHIM_SYNCPOINTS.to_le_bytes());
        Ok(NV_SUCCESS)
    }

    /// GET_VA_REGIONS of the address space of `fd`: the argument is a u64
    /// buffer address, which Eden does not use, the u32 buffer size, a u32
    /// and two regions, each a u64 first address, a u32 page size, a u32
    /// and a u64 number of pages (Eden nvhost_as_gpu.h, IoctlGetVaRegions).
    /// As Eden, Smac sets the buffer size to that of the two regions, and
    /// through Ioctl3 also writes the regions that fit into the second
    /// output, `inline` (nvhost_as_gpu.cpp, GetVARegions3). A file without
    /// an address space gives the NvResult BadValue, as Eden gives.
    fn va_regions(&mut self, fd: u32, argument: &mut [u8], inline: &mut [u8]) -> u32 {
        let Some(space) = self.address_spaces.get(&fd) else {
            return NV_INVALID_VALUE;
        };
        argument[8..12].copy_from_slice(&(2 * VA_REGION_SIZE as u32).to_le_bytes());
        for (index, (address, page_size, pages)) in space.regions().into_iter().enumerate() {
            let region = &mut argument[0x10 + index * VA_REGION_SIZE..][..VA_REGION_SIZE];
            region[0..8].copy_from_slice(&address.to_le_bytes());
            region[8..12].copy_from_slice(&page_size.to_le_bytes());
            region[12..16].fill(0);
            region[16..24].copy_from_slice(&pages.to_le_bytes());
        }
        let fit = inline.len() / VA_REGION_SIZE * VA_REGION_SIZE;
        let length = fit.min(2 * VA_REGION_SIZE);
        inline[..length].copy_from_slice(&argument[0x10..0x10 + length]);
        NV_SUCCESS
    }

    /// An ioctl of /dev/nvmap: the type is 1, and the number gives the
    /// ioctl (libnx nvidia/ioctl/nvmap.c). Gives the NvResult.
    fn nvmap_ioctl(&mut self, number: u32, argument: &mut [u8]) -> Result<u32, Error> {
        let u32_at = |argument: &[u8], offset: usize| {
            u32::from_le_bytes(argument[offset..offset + 4].try_into().unwrap())
        };
        let put = |argument: &mut [u8], offset: usize, value: &[u8]| {
            argument[offset..offset + value.len()].copy_from_slice(value);
        };
        let mut objects = self.nvmap.lock();
        let expected = match number & 0xff {
            0x01 | 0x03 | 0x0e => 8,
            0x04 => 0x20,
            0x05 => 0x18,
            0x09 => 0xc,
            _ => 0,
        };
        if number >> 8 & 0xff != 1 || expected == 0 || argument.len() != expected {
            return Err(Error::Unimplemented(format!(
                "nvdrv /dev/nvmap ioctl {number:#x}"
            )));
        }
        Ok(match number & 0xff {
            // Create: the size, and the new handle.
            0x01 => {
                let size = u32_at(argument, 0);
                if size == 0 {
                    return Ok(NV_INVALID_VALUE);
                }
                let handle = self.nvmap.next_handle();
                objects.insert(
                    handle,
                    NvmapObject {
                        size: size.next_multiple_of(PAGE_SIZE),
                        references: 1,
                        ..NvmapObject::default()
                    },
                );
                put(argument, 4, &handle.to_le_bytes());
                NV_SUCCESS
            }
            // FromId: the ID, and the handle, which is the ID.
            0x03 => {
                let id = u32_at(argument, 0);
                let Some(object) = objects.get_mut(&id) else {
                    return Ok(NV_INVALID_VALUE);
                };
                object.references += 1;
                put(argument, 4, &id.to_le_bytes());
                NV_SUCCESS
            }
            // Alloc: the handle, the heap mask, the flags, the alignment, the
            // kind at 0x10, and the address at 0x18.
            0x04 => {
                let handle = u32_at(argument, 0);
                let mut align = u32_at(argument, 0xc);
                let kind = argument[0x10];
                let address = u64::from_le_bytes(argument[0x18..0x20].try_into().unwrap());
                let Some(object) = objects.get_mut(&handle) else {
                    return Ok(NV_INVALID_VALUE);
                };
                if !align.is_power_of_two() && align != 0 {
                    return Ok(NV_INVALID_VALUE);
                }
                align = align.max(PAGE_SIZE);
                if !object.allocated {
                    // Ryujinx has no memory of its own for an address of 0.
                    if address == 0 {
                        return Ok(NV_INSUFFICIENT_MEMORY);
                    }
                    object.allocated = true;
                    object.align = align;
                    object.kind = kind;
                    object.address = address;
                }
                NV_SUCCESS
            }
            // Free: the handle; gives the address (0 while other references
            // remain), the size, and the flags (1, not freed yet).
            0x05 => {
                let handle = u32_at(argument, 0);
                let Some(object) = objects.get_mut(&handle) else {
                    return Ok(NV_INVALID_VALUE);
                };
                object.references -= 1;
                let freed = object.references == 0;
                let (address, flags): (u64, u32) = if freed { (object.address, 0) } else { (0, 1) };
                put(argument, 8, &address.to_le_bytes());
                put(argument, 0x10, &object.size.to_le_bytes());
                put(argument, 0x14, &flags.to_le_bytes());
                if freed {
                    objects.remove(&handle);
                }
                NV_SUCCESS
            }
            // Param: the handle and the parameter (Ryujinx
            // NvMapHandleParam: Size 1, Align 2, Heap 4, Kind 5, Compr 6;
            // Base and others are errors), and the value.
            0x09 => {
                let handle = u32_at(argument, 0);
                let Some(object) = objects.get(&handle) else {
                    return Ok(NV_INVALID_VALUE);
                };
                let value = match u32_at(argument, 4) {
                    1 => object.size,
                    2 => object.align,
                    4 => 0x4000_0000,
                    5 => u32::from(object.kind),
                    6 => 0,
                    _ => return Ok(NV_INVALID_VALUE),
                };
                put(argument, 8, &value.to_le_bytes());
                NV_SUCCESS
            }
            // GetId: the ID, which is the handle, then the handle.
            0x0e => {
                let handle = u32_at(argument, 4);
                if !objects.contains_key(&handle) {
                    return Ok(NV_INVALID_VALUE);
                }
                put(argument, 0, &handle.to_le_bytes());
                NV_SUCCESS
            }
            _ => unreachable!(),
        })
    }

    /// Close: takes a file descriptor, and gives an NvResult.
    /// The close of a channel frees its sync point, as in Eden
    /// (nvhost_gpu.cpp, ~nvhost_gpu), and its state.
    fn close(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let fd = input_u32("Close", request, 0)?;
        if self.devices.remove(&fd).is_none() {
            return Err(Error::Unsupported(format!(
                "nvdrv Close of the file {fd}, which is not open"
            )));
        }
        if let Some(syncpoint) = self.channel_syncpoints.remove(&fd) {
            self.channels.remove(syncpoint);
            self.syncpoints.free(syncpoint);
        }
        self.allocated_gpfifos.remove(&fd);
        self.channel_objects.remove(&fd);
        self.channel_user_data.remove(&fd);
        self.channel_runlists.remove(&fd);
        self.channel_address_spaces.remove(&fd);
        self.channel_groups.remove(&fd);
        self.address_spaces.remove(&fd);
        self.events.retain(|&(file, _), _| file != fd);
        Ok(reply(&[NV_SUCCESS]))
    }

    /// Initialize: takes the size of the transfer memory, and the process
    /// and the transfer memory as copy handles. Smac gives the devices no
    /// memory of their own, so it does not use the transfer memory, as Eden
    /// (nvdrv/nvdrv_interface.cpp, Initialize) and Ryujinx do not.
    fn initialize(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        input_u32("Initialize", request, 0)?;
        if request.copy_handles.len() != 2 {
            return Err(Error::Unsupported(format!(
                "nvdrv Initialize with {} copy handles, not 2",
                request.copy_handles.len()
            )));
        }
        Ok(reply(&[NV_SUCCESS]))
    }
}

impl NvDrv {
    /// QueryEvent (4, Switchbrew NV_services): takes a file and a u32 event
    /// ID, and gives a copy handle to the event and an NvResult.
    /// /dev/nvhost-ctrl-gpu has events 1 and 2, as in Eden
    /// (nvhost_ctrl_gpu.cpp, QueryEvent: 1 is its error notifier).
    /// /dev/nvhost-gpu has events 1 to 3, as in Eden (nvhost_gpu.cpp,
    /// QueryEvent: two reports of SM exceptions and the error notifier),
    /// and event 7: Lichii says Switch 2 programs wait for it with their
    /// sync point events and that it does not signal it (nvhost_gpu.cpp),
    /// so it gives a warning. Smac signals none of them. Other devices and
    /// IDs give an error that names them.
    fn query_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let fd = input_u32("QueryEvent", request, 0)?;
        let id = input_u32("QueryEvent", request, 4)?;
        let device = self.devices.get(&fd).ok_or_else(|| {
            Error::Unsupported(format!(
                "nvdrv QueryEvent on the file {fd}, which is not open"
            ))
        })?;
        if !matches!(
            (device, id),
            (Device::NvhostCtrlGpu, 1 | 2) | (Device::NvhostGpu, 1..=3 | 7)
        ) {
            return Err(Error::Unimplemented(format!(
                "nvdrv QueryEvent {id} of {}",
                device.path()
            )));
        }
        if (*device, id) == (Device::NvhostGpu, 7) {
            context.warn(
                "nvdrv QueryEvent 7 of /dev/nvhost-gpu has no public documentation; Smac gives \
                 an event that it does not signal, as Lichii does"
                    .to_string(),
            );
        }
        let event = *self
            .events
            .entry((fd, id))
            .or_insert_with(|| context.create_event());
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..reply(&[NV_SUCCESS])
        })
    }

    /// SetGraphicsFirmwareMemoryMarginEnabled (13, [8.0.0+], Switchbrew
    /// NV_services page): takes a u8 bool. Eden gives success and no output
    /// (nvdrv_interface.cpp). Smac gives the GPU firmware no memory, so the
    /// setting changes nothing.
    fn set_graphics_firmware_memory_margin_enabled(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        request
            .bytes::<1>(0)
            .ok_or_else(|| input_error("SetGraphicsFirmwareMemoryMarginEnabled", request))?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for NvDrv {
    const NAME: &'static str = "nvdrv";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Open",
            handler: NvDrv::open,
        },
        Command {
            id: 1,
            name: "Ioctl",
            handler: NvDrv::ioctl,
        },
        Command {
            id: 2,
            name: "Close",
            handler: NvDrv::close,
        },
        Command {
            id: 3,
            name: "Initialize",
            handler: NvDrv::initialize,
        },
        Command {
            id: 4,
            name: "QueryEvent",
            handler: NvDrv::query_event,
        },
        Command {
            id: 11,
            name: "Ioctl2",
            handler: NvDrv::ioctl2,
        },
        Command {
            id: 12,
            name: "Ioctl3",
            handler: NvDrv::ioctl3,
        },
        Command {
            id: 13,
            name: "SetGraphicsFirmwareMemoryMarginEnabled",
            handler: NvDrv::set_graphics_firmware_memory_margin_enabled,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    /// _NV_IOWR of libnx nvidia/ioctl.h for nvmap ioctl `number` with an
    /// argument of `size` bytes.
    fn iowr(number: u32, size: usize) -> u32 {
        3 << 30 | (size as u32) << 16 | 1 << 8 | number
    }

    fn nvdrv() -> NvDrv {
        session(&Graphics::default())
    }

    /// An Open request of `path`, in a send buffer at 0x1000 of `context`.
    fn open_request(context: &mut crate::service::testing::TestContext, path: &str) -> Request {
        let mut bytes = path.as_bytes().to_vec();
        bytes.push(0);
        context.regions.push((0x1000, bytes.clone()));
        Request {
            message_type: 4,
            command: 0,
            sends: vec![crate::ipc::Buffer {
                address: 0x1000,
                size: bytes.len() as u64,
            }],
            ..Request::default()
        }
    }

    /// The GPU devices open, and their ioctls name them.
    #[test]
    fn the_gpu_devices_open() {
        for path in [
            "/dev/nvhost-ctrl-gpu",
            "/dev/nvhost-as-gpu",
            "/dev/nvhost-tsg-gpu",
            "/dev/nvhost-gpu",
        ] {
            let mut context = crate::service::testing::TestContext::default();
            let mut nvdrv = nvdrv();
            let open = open_request(&mut context, path);
            let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
            assert_eq!(reply.data, [0, 0, 0, 0, 0, 0, 0, 0]);
            let mut data = 0_u32.to_le_bytes().to_vec();
            data.extend(0x4701_u32.to_le_bytes());
            let ioctl = Request {
                message_type: 4,
                command: 1,
                data,
                ..Request::default()
            };
            let error =
                crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("unimplemented nvdrv {path} ioctl 0x4701")
            );
        }
    }

    /// GetCharacteristics through Ioctl3 writes the size, the layout of the
    /// Switch 1 and the block of the Switch 2.
    #[test]
    fn get_characteristics_gives_the_switch_2_gpu() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-ctrl-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        let mut input = vec![0xee; 0xe8];
        input[0..8].copy_from_slice(&0xd0_u64.to_le_bytes());
        input[8..16].copy_from_slice(&0x5000_u64.to_le_bytes());
        context.regions.push((0x2000, input));
        context.regions.push((0x3000, vec![0; 0xe8]));
        context.regions.push((0x4000, vec![0xee; 0xd0]));
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(GET_CHARACTERISTICS_3.to_le_bytes());
        let ioctl3 = Request {
            message_type: 4,
            command: 12,
            data,
            sends: vec![buffer(0x2000, 0xe8)],
            receives: vec![buffer(0x3000, 0xe8), buffer(0x4000, 0xd0)],
            ..Request::default()
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl3).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        let output = &context.regions[2].1;
        assert_eq!(output[0..8], 0xd0_u64.to_le_bytes());
        assert_eq!(output[8..16], 0x5000_u64.to_le_bytes());
        // arch, impl, the 3D class and the chip name.
        assert_eq!(output[0x10..0x18], [0x70, 1, 0, 0, 0xe, 0, 0, 0]);
        assert_eq!(output[0x10 + 0x5c..0x10 + 0x60], 0xc797_u32.to_le_bytes());
        assert_eq!(output[0x10 + 0x90..0x10 + 0x95], *b"ga01f");
        // The bytes after the layout of the Switch 1 stay.
        assert!(output[0xb0..].iter().all(|&byte| byte == 0xee));
        let block = &context.regions[3].1;
        assert_eq!(block[..0xa0], output[0x10..0xb0]);
        assert_eq!(block[0x70..0x74], [0x40, 0, 0x40, 0]);
        assert_eq!(block[0xb4..0xb8], 64_u32.to_le_bytes());
        assert!(block[0xa0..0xb4].iter().all(|&byte| byte == 0));
        assert_eq!(context.warnings.len(), 1);
    }

    /// GetTpcMasks through Ioctl3 gives the mask 3 for a mask buffer.
    #[test]
    fn get_tpc_masks_gives_two_tpcs() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-ctrl-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(GET_TPC_MASKS_3.to_le_bytes());
        let ioctl3 = Request {
            message_type: 4,
            command: 12,
            data,
            sends: vec![buffer(0x2000, 0x18)],
            receives: vec![buffer(0x3000, 0x18), buffer(0x4000, 4)],
            ..Request::default()
        };
        for (size, mask) in [(0, 0), (4, 3)] {
            let mut input = vec![0; 0x18];
            input[0..4].copy_from_slice(&u32::to_le_bytes(size));
            context.regions.truncate(1);
            context.regions.push((0x2000, input));
            context.regions.push((0x3000, vec![0xee; 0x18]));
            context.regions.push((0x4000, vec![0xee; 4]));
            let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl3).unwrap();
            assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
            assert_eq!(context.regions[2].1[0x10..0x14], u32::to_le_bytes(mask));
            assert_eq!(context.regions[3].1, u32::to_le_bytes(mask));
        }
    }

    /// VsmsMapping gives GPC 0 and two SMs for each TPC.
    #[test]
    fn vsms_mapping_gives_two_sms_for_each_tpc() {
        let mut context = crate::service::testing::TestContext::default();
        let mut inline = [0xc0; 9];
        assert_eq!(vsms_mapping(&mut context, &mut inline).unwrap(), NV_SUCCESS);
        assert_eq!(inline, [0, 0, 0, 0, 0, 1, 0, 1, 0xc0]);
        assert!(vsms_mapping(&mut context, &mut [0xc0]).is_err());
    }

    /// The output of the read-only ioctl `number` of the GPU control
    /// device, with `size` bytes.
    fn gpu_ioctl_output(number: u32, size: usize) -> Vec<u8> {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-ctrl-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        context.regions.push((0x3000, vec![0xee; size]));
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(number.to_le_bytes());
        let ioctl = Request {
            message_type: 4,
            command: 1,
            data,
            receives: vec![crate::ipc::Buffer {
                address: 0x3000,
                size: size as u64,
            }],
            ..Request::default()
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        assert_eq!(context.warnings.len(), 1);
        context.regions.pop().unwrap().1
    }

    /// The GPU control device has events 1 and 2, one for each ID.
    #[test]
    fn the_gpu_control_device_has_two_events() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        for path in ["/dev/nvhost-ctrl-gpu", "/dev/nvmap", "/dev/nvhost-gpu"] {
            context.regions.clear();
            let open = open_request(&mut context, path);
            crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        }
        let query = |fd: u32, id: u32| Request {
            message_type: 4,
            command: 4,
            data: [fd, id]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..Request::default()
        };
        for (id, event) in [(1, 0), (2, 1), (1, 0)] {
            let reply =
                crate::service::Session::invoke(&mut nvdrv, &mut context, &query(0, id)).unwrap();
            assert_eq!(
                reply.copy_handles,
                [crate::service::testing::event_handle(EventId(event))]
            );
            assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        }
        for (id, event) in [(3, 2), (7, 3)] {
            let reply =
                crate::service::Session::invoke(&mut nvdrv, &mut context, &query(2, id)).unwrap();
            assert_eq!(
                reply.copy_handles,
                [crate::service::testing::event_handle(EventId(event))]
            );
        }
        assert_eq!(context.warnings.len(), 1);
        for (fd, id, error) in [
            (
                0,
                3,
                "unimplemented nvdrv QueryEvent 3 of /dev/nvhost-ctrl-gpu",
            ),
            (1, 1, "unimplemented nvdrv QueryEvent 1 of /dev/nvmap"),
            (2, 4, "unimplemented nvdrv QueryEvent 4 of /dev/nvhost-gpu"),
            (
                3,
                1,
                "unsupported: nvdrv QueryEvent on the file 3, which is not open",
            ),
        ] {
            let result = crate::service::Session::invoke(&mut nvdrv, &mut context, &query(fd, id));
            assert_eq!(result.unwrap_err().to_string(), error);
        }
    }

    /// INITIALIZE_EX sets the address space of its file once.
    #[test]
    fn an_address_space_initializes_once() {
        let mut nvdrv = nvdrv();
        let mut argument = [0; 0x28];
        argument[8..12].copy_from_slice(&0x30000_u32.to_le_bytes());
        assert_eq!(
            nvdrv.initialize_address_space(3, &argument).unwrap(),
            NV_INVALID_VALUE
        );
        argument[8..12].copy_from_slice(&0_u32.to_le_bytes());
        argument[16..24].copy_from_slice(&0x10_0000_u64.to_le_bytes());
        argument[24..32].copy_from_slice(&0x80_0000_0000_u64.to_le_bytes());
        assert_eq!(
            nvdrv.initialize_address_space(3, &argument).unwrap(),
            NV_SUCCESS
        );
        assert_eq!(nvdrv.address_spaces[&3].split, 0x80_0000_0000);
        assert!(nvdrv.initialize_address_space(3, &argument).is_err());
    }

    /// Each channel gets a sync point, and ALLOC_GPFIFO_EX2 gives its fence
    /// once.
    #[test]
    fn a_gpfifo_gives_the_fence_of_the_channel() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        for path in ["/dev/nvhost-gpu", "/dev/nvhost-gpu"] {
            context.regions.clear();
            let open = open_request(&mut context, path);
            crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        }
        let mut argument = [0xee; 32];
        assert_eq!(nvdrv.allocate_gpfifo(1, &mut argument), NV_SUCCESS);
        assert_eq!(argument[12..20], [2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(argument[20..], [0xee; 12]);
        assert_eq!(
            nvdrv.allocate_gpfifo(1, &mut argument),
            NV_ALREADY_ALLOCATED
        );
    }

    /// SET_ERROR_NOTIFIER, SET_TIMEOUT, SET_PREEMPTION_MODE and ZCULL_BIND
    /// succeed and leave their argument.
    #[test]
    fn the_error_notifier_and_the_timeout_of_a_channel_are_set() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        context.regions.push((0x2000, vec![7; 24]));
        context.regions.push((0x3000, vec![0; 24]));
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(SET_ERROR_NOTIFIER.to_le_bytes());
        let ioctl = Request {
            message_type: 4,
            command: 1,
            data,
            sends: vec![buffer(0x2000, 24)],
            receives: vec![buffer(0x3000, 24)],
            ..Request::default()
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        assert_eq!(context.regions[2].1, [7; 24]);
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(SET_TIMEOUT.to_le_bytes());
        let timeout = Request {
            data,
            sends: vec![buffer(0x2000, 4)],
            receives: vec![],
            ..ioctl
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &timeout).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(SET_PREEMPTION_MODE.to_le_bytes());
        let preemption = Request {
            data,
            sends: vec![buffer(0x2000, 8)],
            receives: vec![buffer(0x3000, 8)],
            ..timeout
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &preemption).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        assert_eq!(context.regions[2].1[..8], [7; 8]);
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(ZCULL_BIND.to_le_bytes());
        let zcull = Request {
            data,
            sends: vec![buffer(0x2000, 16)],
            receives: vec![buffer(0x3000, 16)],
            ..preemption
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &zcull).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
    }

    /// A channel keeps its user data.
    #[test]
    fn a_channel_keeps_its_user_data() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        context
            .regions
            .push((0x2000, 0x1234_5678_9abc_u64.to_le_bytes().to_vec()));
        context.regions.push((0x3000, vec![0xee; 8]));
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let ioctl = |number: u32| {
            let mut data = 0_u32.to_le_bytes().to_vec();
            data.extend(number.to_le_bytes());
            Request {
                message_type: 4,
                command: 1,
                data,
                sends: vec![buffer(0x2000, 8)],
                receives: vec![buffer(0x3000, 8)],
                ..Request::default()
            }
        };
        crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl(GET_USER_DATA)).unwrap();
        assert_eq!(context.regions[2].1, [0; 8]);
        crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl(SET_USER_DATA)).unwrap();
        crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl(GET_USER_DATA)).unwrap();
        assert_eq!(context.regions[2].1, 0x1234_5678_9abc_u64.to_le_bytes());
    }

    /// SUBMIT_GPFIFO2 gives the fence of the channel, and its work
    /// completes at once.
    #[test]
    fn a_submission_gives_the_fence_of_the_channel() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        for _ in 0..2 {
            context.regions.clear();
            let open = open_request(&mut context, "/dev/nvhost-gpu");
            crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        }
        let submit = |flags: u32, fence: (u32, u32)| {
            let mut argument = [0; 24];
            argument[8..12].copy_from_slice(&2_u32.to_le_bytes());
            argument[12..16].copy_from_slice(&flags.to_le_bytes());
            argument[16..20].copy_from_slice(&fence.0.to_le_bytes());
            argument[20..24].copy_from_slice(&fence.1.to_le_bytes());
            argument
        };
        let entries = [0; 16];
        // FENCE_INCREMENT on channel 1, whose sync point is 2.
        let mut argument = submit(2, (0, 0));
        assert_eq!(
            nvdrv
                .submit_gpfifo(&mut context, 1, &mut argument, &entries)
                .unwrap(),
            NV_SUCCESS
        );
        assert_eq!(argument[12..24], [0, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0]);
        // FENCE_WAIT for the fence of channel 0, FENCE_INCREMENT and
        // INCREMENT_VALUE of 3.
        let mut argument = submit(0x103, (1, 0));
        assert_eq!(
            nvdrv
                .submit_gpfifo(&mut context, 1, &mut argument, &entries)
                .unwrap(),
            NV_INVALID_PARAMETER
        );
        let mut argument = submit(0x102, (1, 3));
        nvdrv
            .submit_gpfifo(&mut context, 1, &mut argument, &entries)
            .unwrap();
        assert_eq!(argument[20..24], 7_u32.to_le_bytes());
        let mut argument = submit(1, (1, 0));
        assert_eq!(
            nvdrv
                .submit_gpfifo(&mut context, 0, &mut argument, &entries)
                .unwrap(),
            NV_SUCCESS
        );
        assert_eq!(argument[16..24], [1, 0, 0, 0, 0, 0, 0, 0]);
        let mut argument = submit(1, (26, 0));
        assert!(
            nvdrv
                .submit_gpfifo(&mut context, 0, &mut argument, &entries)
                .is_err()
        );
        let mut argument = submit(0, (0, 0));
        assert!(
            nvdrv
                .submit_gpfifo(&mut context, 0, &mut argument, &entries[..8])
                .is_err()
        );
    }

    /// A fence of a channel of another session counts, and the close of a
    /// channel frees its sync point.
    #[test]
    fn sessions_share_the_sync_points_of_their_channels() {
        let graphics = Graphics::default();
        let mut context = crate::service::testing::TestContext::default();
        let (mut first, mut second) = (session(&graphics), session(&graphics));
        for nvdrv in [&mut first, &mut second] {
            context.regions.clear();
            let open = open_request(&mut context, "/dev/nvhost-gpu");
            crate::service::Session::invoke(nvdrv, &mut context, &open).unwrap();
        }
        assert_eq!(first.channel_syncpoints[&0], 1);
        assert_eq!(second.channel_syncpoints[&0], 2);
        // FENCE_WAIT in the second session for the fence of the first.
        let mut argument = [0; 24];
        argument[12..16].copy_from_slice(&1_u32.to_le_bytes());
        argument[16..20].copy_from_slice(&1_u32.to_le_bytes());
        let result = second.submit_gpfifo(&mut context, 0, &mut argument, &[]);
        assert_eq!(result.unwrap(), NV_SUCCESS);
        // The close of the first channel frees sync point 1.
        let close = Request {
            message_type: 4,
            command: 2,
            data: 0_u32.to_le_bytes().to_vec(),
            ..Request::default()
        };
        crate::service::Session::invoke(&mut first, &mut context, &close).unwrap();
        assert!(!graphics.syncpoints.is_allocated(1));
        let mut argument = [0; 24];
        argument[12..16].copy_from_slice(&1_u32.to_le_bytes());
        argument[16..20].copy_from_slice(&1_u32.to_le_bytes());
        assert!(
            second
                .submit_gpfifo(&mut context, 0, &mut argument, &[])
                .is_err()
        );
        context.regions.clear();
        let open = open_request(&mut context, "/dev/nvhost-gpu");
        crate::service::Session::invoke(&mut first, &mut context, &open).unwrap();
        assert_eq!(first.channel_syncpoints[&1], 1);
    }

    /// The null GPU runs the entries of a submission: a semaphore release
    /// reaches the guest memory.
    #[test]
    fn a_submission_runs_its_semaphores() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        // A pushbuffer at GPU 0x8000_0000 (guest 0x2000) that releases 3
        // at GPU 0x8000_1000 (guest 0x3000): SEMAPHOREA to D, INC_METHOD on
        // subchannel 6.
        nvdrv.gpu_mappings.map(0x8000_0000, 0x2000, 0x2000);
        let words: [u32; 5] = [0x2004_c004, 0, 0x8000_1000, 3, 0x0110_0002];
        let pushbuffer = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        context.regions.push((0x2000, pushbuffer));
        context.regions.push((0x3000, vec![0; 4]));
        let mut entry = 0x8000_0000_u32.to_le_bytes().to_vec();
        entry.extend((5_u32 << 10).to_le_bytes());
        let mut argument = [0; 24];
        argument[8..12].copy_from_slice(&1_u32.to_le_bytes());
        let result = nvdrv.submit_gpfifo(&mut context, 0, &mut argument, &entry);
        assert_eq!(result.unwrap(), NV_SUCCESS);
        assert_eq!(context.regions[2].1, 3_u32.to_le_bytes());
    }

    /// A channel has one object of each class of the GPU.
    #[test]
    fn a_channel_has_one_object_of_each_class() {
        let mut nvdrv = nvdrv();
        let object = |class: u32| {
            let mut argument = [0; 16];
            argument[0..4].copy_from_slice(&class.to_le_bytes());
            argument[4..8].copy_from_slice(&1_u32.to_le_bytes());
            argument
        };
        let mut argument = object(0xc797);
        assert_eq!(nvdrv.allocate_object(1, &mut argument).unwrap(), NV_SUCCESS);
        assert_eq!(argument[4..8], [0; 4]);
        assert_eq!(
            nvdrv.allocate_object(1, &mut object(0xc797)).unwrap(),
            NV_ALREADY_ALLOCATED
        );
        assert_eq!(
            nvdrv.allocate_object(2, &mut object(0xc797)).unwrap(),
            NV_SUCCESS
        );
        assert_eq!(
            nvdrv.allocate_object(1, &mut object(0xb197)).unwrap(),
            NV_INVALID_PARAMETER
        );
        assert!(nvdrv.allocate_object(1, &mut object(0)).is_err());
    }

    /// SET_TIMESLICE of a group succeeds.
    #[test]
    fn the_timeslice_of_a_group_is_set() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-tsg-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        context
            .regions
            .push((0x2000, 2000_u32.to_le_bytes().to_vec()));
        context.regions.push((0x3000, vec![0; 4]));
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(TSG_SET_TIMESLICE.to_le_bytes());
        let ioctl = Request {
            message_type: 4,
            command: 1,
            data,
            sends: vec![buffer(0x2000, 4)],
            receives: vec![buffer(0x3000, 4)],
            ..Request::default()
        };
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap();
        assert_eq!(reply.data, NV_SUCCESS.to_le_bytes());
        assert_eq!(context.regions[2].1, 2000_u32.to_le_bytes());
    }

    /// A group binds a channel once, with a subcontext below 64.
    #[test]
    fn a_group_binds_a_channel() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        for path in ["/dev/nvhost-tsg-gpu", "/dev/nvhost-gpu"] {
            context.regions.clear();
            let open = open_request(&mut context, path);
            crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        }
        let bind = |channel: u32, subcontext: u32| {
            let mut argument = [0; 24];
            argument[0..4].copy_from_slice(&channel.to_le_bytes());
            argument[4..8].copy_from_slice(&subcontext.to_le_bytes());
            argument
        };
        assert!(nvdrv.bind_channel_to_group(0, &bind(0, 0)).is_err());
        assert!(nvdrv.bind_channel_to_group(0, &bind(1, 64)).is_err());
        assert_eq!(
            nvdrv.bind_channel_to_group(0, &bind(1, 63)).unwrap(),
            NV_SUCCESS
        );
        assert_eq!(nvdrv.channel_groups[&1], (0, 63));
        assert!(nvdrv.bind_channel_to_group(0, &bind(1, 0)).is_err());
        // UNBIND_CHANNEL takes the channel out of its group only.
        assert!(
            nvdrv
                .unbind_channel_from_group(1, &1_u32.to_le_bytes())
                .is_err()
        );
        assert!(
            nvdrv
                .unbind_channel_from_group(0, &0_u32.to_le_bytes())
                .is_err()
        );
        assert_eq!(
            nvdrv
                .unbind_channel_from_group(0, &1_u32.to_le_bytes())
                .unwrap(),
            NV_SUCCESS
        );
        assert!(!nvdrv.channel_groups.contains_key(&1));
        assert!(
            nvdrv
                .unbind_channel_from_group(0, &1_u32.to_le_bytes())
                .is_err()
        );
        assert_eq!(
            nvdrv.bind_channel_to_group(0, &bind(1, 0)).unwrap(),
            NV_SUCCESS
        );
    }

    /// An address space binds channels, not other files.
    #[test]
    fn an_address_space_binds_a_channel() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        for path in ["/dev/nvhost-as-gpu", "/dev/nvhost-gpu"] {
            context.regions.clear();
            let open = open_request(&mut context, path);
            crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        }
        assert!(nvdrv.bind_channel(0, &1_u32.to_le_bytes()).is_err());
        nvdrv.initialize_address_space(0, &[0; 0x28]).unwrap();
        assert!(nvdrv.bind_channel(0, &0_u32.to_le_bytes()).is_err());
        assert_eq!(
            nvdrv.bind_channel(0, &1_u32.to_le_bytes()).unwrap(),
            NV_SUCCESS
        );
        assert_eq!(nvdrv.channel_address_spaces[&1], 0);
    }

    /// A channel opens once, on the runlist of an engine.
    #[test]
    fn a_channel_opens_on_a_runlist_of_an_engine() {
        let mut nvdrv = nvdrv();
        assert_eq!(
            nvdrv.open_channel(2, &1_i32.to_le_bytes()).unwrap(),
            NV_SUCCESS
        );
        assert_eq!(nvdrv.channel_runlists[&2], 1);
        assert!(nvdrv.open_channel(2, &0_i32.to_le_bytes()).is_err());
        let error = nvdrv.open_channel(3, &2_i32.to_le_bytes()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: nvdrv /dev/nvhost-gpu CHANNEL_OPEN with the runlist 2, which no \
             engine has"
        );
    }

    /// GET_VA_REGIONS gives the small and the big pages.
    #[test]
    fn the_va_regions_are_the_pages_of_the_space() {
        let mut nvdrv = nvdrv();
        let mut argument = [0xee; 0x40];
        assert_eq!(
            nvdrv.va_regions(3, &mut argument, &mut []),
            NV_INVALID_VALUE
        );
        let mut initialize = [0; 0x28];
        initialize[16..24].copy_from_slice(&0x10_0000_u64.to_le_bytes());
        initialize[24..32].copy_from_slice(&0x80_0000_0000_u64.to_le_bytes());
        nvdrv.initialize_address_space(3, &initialize).unwrap();
        let mut inline = [0xee; 0x20];
        assert_eq!(nvdrv.va_regions(3, &mut argument, &mut inline), NV_SUCCESS);
        // One region fits in the second output.
        assert_eq!(inline[..0x18], argument[0x10..0x28]);
        assert_eq!(inline[0x18..], [0xee; 8]);
        assert_eq!(argument[0..8], [0xee; 8]);
        assert_eq!(argument[8..12], 0x30_u32.to_le_bytes());
        assert_eq!(argument[0x10..0x18], 0x10_0000_u64.to_le_bytes());
        assert_eq!(argument[0x18..0x20], [0, 0x10, 0, 0, 0, 0, 0, 0]);
        assert_eq!(argument[0x20..0x28], 0x7ff_ff00_u64.to_le_bytes());
        assert_eq!(argument[0x28..0x30], 0x80_0000_0000_u64.to_le_bytes());
        assert_eq!(argument[0x38..0x40], 0x8000_u64.to_le_bytes());
    }

    /// The shim is on the last page of the range of Lichii.
    #[test]
    fn the_syncpoint_shim_is_where_lichii_puts_it() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let mut argument = [0; 0x10];
        assert_eq!(
            nvdrv
                .syncpoint_shim(&mut context, 3, &mut argument)
                .unwrap(),
            NV_NOT_SUPPORTED
        );
        let mut initialize = [0; 0x28];
        initialize[16..24].copy_from_slice(&0x10_0000_u64.to_le_bytes());
        initialize[24..32].copy_from_slice(&0x80_0000_0000_u64.to_le_bytes());
        nvdrv.initialize_address_space(3, &initialize).unwrap();
        nvdrv
            .syncpoint_shim(&mut context, 3, &mut argument)
            .unwrap();
        assert_eq!(argument[0..8], 0x80_ffff_f000_u64.to_le_bytes());
        assert_eq!(argument[8..16], [4, 0, 0, 0, 192, 0, 0, 0]);
        initialize[32..40].copy_from_slice(&0x4_0000_0000_u64.to_le_bytes());
        nvdrv.initialize_address_space(4, &initialize).unwrap();
        nvdrv
            .syncpoint_shim(&mut context, 4, &mut argument)
            .unwrap();
        assert_eq!(argument[0..8], 0x7f_ffff_f000_u64.to_le_bytes());
        // An address space that ends below one page has no shim.
        let mut small = [0; 0x28];
        small[16..24].copy_from_slice(&1_u64.to_le_bytes());
        small[24..32].copy_from_slice(&0x10_u64.to_le_bytes());
        small[32..40].copy_from_slice(&0x8_u64.to_le_bytes());
        nvdrv.initialize_address_space(5, &small).unwrap();
        assert!(
            nvdrv
                .syncpoint_shim(&mut context, 5, &mut argument)
                .is_err()
        );
        assert_eq!(context.warnings.len(), 2);
    }

    /// GetEngineInfo gives the size that the engines need, then the
    /// engines.
    #[test]
    fn get_engine_info_gives_two_engines() {
        let mut context = crate::service::testing::TestContext::default();
        let mut argument = [0; 0x10];
        let mut inline = [0xee; 0x20];
        assert_eq!(
            get_engine_info(&mut context, &mut argument, &mut inline),
            NV_SUCCESS
        );
        assert_eq!(argument[0..4], 0x20_u32.to_le_bytes());
        assert_eq!(inline, [0xee; 0x20]);
        get_engine_info(&mut context, &mut argument, &mut inline);
        assert_eq!(inline[0..0x10], [0; 0x10]);
        assert_eq!(inline[0x10..0x14], 2_u32.to_le_bytes());
        assert_eq!(inline[0x18..0x1c], 1_u32.to_le_bytes());
    }

    /// ZBC_SET_TABLE takes the types 0 to 2.
    #[test]
    fn zbc_set_table_checks_the_type() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-ctrl-gpu");
        crate::service::Session::invoke(&mut nvdrv, &mut context, &open).unwrap();
        let mut data = 0_u32.to_le_bytes().to_vec();
        data.extend(ZBC_SET_TABLE.to_le_bytes());
        let ioctl = Request {
            message_type: 4,
            command: 1,
            data,
            sends: vec![crate::ipc::Buffer {
                address: 0x2000,
                size: 0x2c,
            }],
            ..Request::default()
        };
        for (kind, result) in [
            (1_u32, NV_SUCCESS),
            (2, NV_SUCCESS),
            (3, NV_INVALID_PARAMETER),
        ] {
            let mut entry = vec![0; 0x2c];
            entry[0x28..0x2c].copy_from_slice(&kind.to_le_bytes());
            context.regions.truncate(1);
            context.regions.push((0x2000, entry));
            let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap();
            assert_eq!(reply.data, result.to_le_bytes());
        }
    }

    #[test]
    fn the_zcull_context_size_is_1() {
        assert_eq!(gpu_ioctl_output(ZCULL_GET_CTX_SIZE, 4), 1_u32.to_le_bytes());
    }

    #[test]
    fn the_zcull_info_is_that_of_eden() {
        let info = gpu_ioctl_output(ZCULL_GET_INFO, 0x28);
        assert_eq!(info[0..4], 0x20_u32.to_le_bytes());
        assert_eq!(info[0x24..0x28], 0x10_u32.to_le_bytes());
    }

    #[test]
    fn the_firmware_memory_margin_takes_a_bool() {
        let mut nvdrv = nvdrv();
        let request = Request {
            message_type: 4,
            command: 13,
            data: vec![1],
            ..Request::default()
        };
        let mut context = crate::service::testing::TestContext::default();
        let reply = crate::service::Session::invoke(&mut nvdrv, &mut context, &request).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let empty = Request {
            data: vec![],
            ..request
        };
        assert!(crate::service::Session::invoke(&mut nvdrv, &mut context, &empty).is_err());
    }

    #[test]
    fn ioctl_numbers_give_their_size_and_direction() {
        // NVMAP_IOC_CREATE: read and write, 8 bytes, type 1, number 1.
        assert_eq!(iowr(1, 8), 0xc008_0101);
        assert_eq!(ioctl_size(0xc008_0101), 8);
        assert_eq!(ioctl_direction(0xc008_0101), IOC_READ | IOC_WRITE);
    }

    #[test]
    fn nvmap_errors_give_their_nvresult() {
        let mut nvdrv = nvdrv();
        let mut create = [0; 8];
        assert_eq!(
            nvdrv.nvmap_ioctl(iowr(1, 8), &mut create).unwrap(),
            NV_INVALID_VALUE
        );
        create[0..4].copy_from_slice(&0x1800_u32.to_le_bytes());
        assert_eq!(
            nvdrv.nvmap_ioctl(iowr(1, 8), &mut create).unwrap(),
            NV_SUCCESS
        );
        // Handle 4, with the size in pages.
        assert_eq!(create[4..8], 4_u32.to_le_bytes());
        assert_eq!(nvdrv.nvmap.get(4).unwrap().size, 0x2000);
        // Alloc with no address.
        let mut alloc = [0; 0x20];
        alloc[0..4].copy_from_slice(&4_u32.to_le_bytes());
        let result = nvdrv.nvmap_ioctl(iowr(4, 0x20), &mut alloc).unwrap();
        assert_eq!(result, NV_INSUFFICIENT_MEMORY);
        // Param Base (3).
        let mut param = [0; 0xc];
        param[0..4].copy_from_slice(&4_u32.to_le_bytes());
        param[4..8].copy_from_slice(&3_u32.to_le_bytes());
        assert_eq!(
            nvdrv.nvmap_ioctl(iowr(9, 0xc), &mut param).unwrap(),
            NV_INVALID_VALUE
        );
        // Another reference with FromId, then two frees.
        let mut from_id = [0; 8];
        from_id[0..4].copy_from_slice(&4_u32.to_le_bytes());
        assert_eq!(
            nvdrv.nvmap_ioctl(iowr(3, 8), &mut from_id).unwrap(),
            NV_SUCCESS
        );
        let mut free = [0; 0x18];
        free[0..4].copy_from_slice(&4_u32.to_le_bytes());
        nvdrv.nvmap_ioctl(iowr(5, 0x18), &mut free).unwrap();
        // Not freed yet.
        assert_eq!(free[0x14..0x18], 1_u32.to_le_bytes());
        nvdrv.nvmap_ioctl(iowr(5, 0x18), &mut free).unwrap();
        assert_eq!(free[0x14..0x18], 0_u32.to_le_bytes());
        assert!(nvdrv.nvmap.get(4).is_none());
        // An unknown handle.
        assert_eq!(
            nvdrv.nvmap_ioctl(iowr(5, 0x18), &mut free).unwrap(),
            NV_INVALID_VALUE
        );
        // The next object does not get the freed handle.
        nvdrv.nvmap_ioctl(iowr(1, 8), &mut create).unwrap();
        assert_eq!(create[4..8], 8_u32.to_le_bytes());
    }

    #[test]
    fn unknown_ioctls_stop_the_run() {
        let mut nvdrv = nvdrv();
        let error = nvdrv.nvmap_ioctl(iowr(0x20, 8), &mut [0; 8]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented nvdrv /dev/nvmap ioctl 0xc0080120"
        );
        // The size of the argument does not match the ioctl.
        assert!(nvdrv.nvmap_ioctl(iowr(1, 4), &mut [0; 4]).is_err());
    }
}

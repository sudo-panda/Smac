// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! nvdrv, the service of the NVIDIA devices, with the devices that a libnx
//! framebuffer uses: /dev/nvmap, the memory objects that the GPU and the
//! display read, and /dev/nvhost-ctrl, which libnx opens for its fences
//! (nvidia/fence.c, nvFenceInit). Switch 2 programs also open
//! /dev/nvhost-ctrl-gpu, the control device of the GPU (Switchbrew
//! NV_services), through nvsrv.
//!
//! The commands and the ioctls are those that libnx sends (services/nv.c;
//! nvidia/ioctl/nvmap.c), and the values those of Ryujinx
//! (Services/Nv/INvDrvServices.cs; NvDrvServices/NvMap/NvMapDeviceFile.cs).
//! Each command gives an NvResult (Ryujinx Types/NvResult.cs) after its
//! output. A device or an ioctl that Smac does not implement stops the run
//! with an error that names it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Registry, Service};

/// NvResult values of Ryujinx (Types/NvResult.cs).
pub const NV_SUCCESS: u32 = 0;
pub const NV_INSUFFICIENT_MEMORY: u32 = 6;
pub const NV_INVALID_VALUE: u32 = 11;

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

/// A device that a session opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Device {
    Nvmap,
    NvhostCtrl,
    NvhostCtrlGpu,
}

/// A session to nvdrv. Clones of the session share it.
pub struct NvDrv {
    nvmap: Nvmap,
    devices: BTreeMap<u32, Device>,
    next_fd: u32,
}

/// Adds nvdrv to `registry`, with the nvmap objects `nvmap`.
pub fn register(registry: &mut Registry, nvmap: &Nvmap) {
    let nvmap = nvmap.clone();
    registry.register_with(move || session(&nvmap));
}

/// A new nvdrv session with no open devices, with the nvmap objects
/// `nvmap`.
pub fn session(nvmap: &Nvmap) -> NvDrv {
    NvDrv {
        nvmap: nvmap.clone(),
        devices: BTreeMap::new(),
        next_fd: 0,
    }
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
            _ => return Err(Error::Unimplemented(format!("nvdrv device {path}"))),
        };
        let fd = self.next_fd;
        self.next_fd += 1;
        self.devices.insert(fd, device);
        Ok(reply(&[fd, NV_SUCCESS]))
    }

    /// Ioctl: takes a file descriptor and an ioctl number, and the argument
    /// in an auto-select input buffer; gives an NvResult, and the argument
    /// in an auto-select output buffer.
    fn ioctl(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let fd = input_u32("Ioctl", request, 0)?;
        let number = input_u32("Ioctl", request, 4)?;
        let device = *self.devices.get(&fd).ok_or_else(|| {
            Error::Unsupported(format!("nvdrv Ioctl on the file {fd}, which is not open"))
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
        let result = match device {
            Device::Nvmap => self.nvmap_ioctl(number, &mut argument)?,
            Device::NvhostCtrl => {
                return Err(Error::Unimplemented(format!(
                    "nvdrv /dev/nvhost-ctrl ioctl {number:#x}"
                )));
            }
            Device::NvhostCtrlGpu => {
                return Err(Error::Unimplemented(format!(
                    "nvdrv /dev/nvhost-ctrl-gpu ioctl {number:#x}"
                )));
            }
        };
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
    fn close(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let fd = input_u32("Close", request, 0)?;
        if self.devices.remove(&fd).is_none() {
            return Err(Error::Unsupported(format!(
                "nvdrv Close of the file {fd}, which is not open"
            )));
        }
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
        NvDrv {
            nvmap: Nvmap::default(),
            devices: BTreeMap::new(),
            next_fd: 0,
        }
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

    /// The GPU control device opens, and its ioctls name it.
    #[test]
    fn the_gpu_control_device_opens() {
        let mut context = crate::service::testing::TestContext::default();
        let mut nvdrv = nvdrv();
        let open = open_request(&mut context, "/dev/nvhost-ctrl-gpu");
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
        let error = crate::service::Session::invoke(&mut nvdrv, &mut context, &ioctl).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented nvdrv /dev/nvhost-ctrl-gpu ioctl 0x4701"
        );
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

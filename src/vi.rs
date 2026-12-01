// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! vi, the display service, with what a libnx framebuffer program uses
//! (libnx services/vi.c and display/): vi:u, its IApplicationDisplayService
//! with the default display and stray layers, and the binder relay
//! (IHOSBinderDriverRelay) to the IGraphicBufferProducer of each layer.
//!
//! The commands and their values are those of Ryujinx (Services/Vi and
//! Services/SurfaceFlinger). A command, a display or a transaction that
//! Smac does not implement stops the run with an error that names it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::buffer_queue::{BufferQueue, EventChange, FENCE_SIZE, Fence, GraphicBuffer, QueueInput};
use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::parcel::{ParcelReader, ParcelWriter};
use crate::service::{Command, Context, Registry, Service};

/// vi Results (Ryujinx Services/Vi/ResultCode.cs): module 114.
const RESULT_PERMISSION_DENIED: u32 = 5 << 9 | 114;
const RESULT_INVALID_VALUE: u32 = 7 << 9 | 114;
const RESULT_ALREADY_OPENED: u32 = 9 << 9 | 114;

/// The policy of GetDisplayService for applications (Ryujinx
/// ViServiceType.Application; libnx _viInitialize sends 0 for vi:u).
const POLICY_APPLICATION: u32 = 0;

/// The display that Smac has, and its ID: the index of "Default" in the
/// displays of Ryujinx (IApplicationDisplayService, _displayInfo).
const DEFAULT_DISPLAY: &str = "Default";
const DEFAULT_DISPLAY_ID: u64 = 0;

/// The size of a display name (libnx ViDisplayName).
const DISPLAY_NAME_SIZE: usize = 0x40;

/// The interface of the binder objects (libnx display/buffer_producer.c).
const PRODUCER_INTERFACE: &str = "android.gui.IGraphicBufferProducer";

/// The type of the native handle that GetNativeHandle gives: the buffer
/// free event (Ryujinx IGraphicBufferProducer.GetNativeHandle).
const BUFFER_FREE_EVENT: u32 = 0xf;

/// IGraphicBufferProducer transactions (libnx display/buffer_producer.c).
mod transaction {
    pub const REQUEST_BUFFER: u32 = 1;
    pub const DEQUEUE_BUFFER: u32 = 3;
    pub const QUEUE_BUFFER: u32 = 7;
    pub const CANCEL_BUFFER: u32 = 8;
    pub const CONNECT: u32 = 10;
    pub const DISCONNECT: u32 = 11;
    pub const SET_PREALLOCATED_BUFFER: u32 = 14;

    /// The names of the transactions of libnx, for errors.
    pub const NAMES: [&str; 14] = [
        "RequestBuffer",
        "SetBufferCount",
        "DequeueBuffer",
        "DetachBuffer",
        "DetachNextBuffer",
        "AttachBuffer",
        "QueueBuffer",
        "CancelBuffer",
        "Query",
        "Connect",
        "Disconnect",
        "SetSidebandStream",
        "AllocateBuffers",
        "SetPreallocatedBuffer",
    ];
}

/// A layer: its binder object, a buffer queue, and the buffer free event
/// of the queue.
#[derive(Debug)]
pub struct Layer {
    pub binder_id: i32,
    pub queue: BufferQueue,
    pub event: EventId,
}

/// The layers of the display.
#[derive(Debug)]
pub struct Layers {
    pub layers: BTreeMap<u64, Layer>,
    /// The layer that the display shows: the last layer that the program
    /// created (Ryujinx SurfaceFlinger.SetRenderLayer).
    pub render_layer: Option<u64>,
    next_binder_id: i32,
}

impl Default for Layers {
    fn default() -> Layers {
        Layers {
            layers: BTreeMap::new(),
            render_layer: None,
            // Ryujinx HOSBinderDriverServer gives binder IDs from 1.
            next_binder_id: 1,
        }
    }
}

impl Layers {
    /// Removes the layer `id`, if it exists. If the display showed it, the
    /// display shows the layer with the highest ID, if there is one
    /// (Ryujinx SurfaceFlinger.CloseLayer).
    fn remove(&mut self, id: u64) -> bool {
        if self.layers.remove(&id).is_none() {
            return false;
        }
        if self.render_layer == Some(id) {
            self.render_layer = self.layers.keys().next_back().copied();
        }
        true
    }

    fn by_binder(&mut self, binder_id: i32) -> Option<&mut Layer> {
        self.layers
            .values_mut()
            .find(|layer| layer.binder_id == binder_id)
    }
}

/// The layers of the display, which vi and the compositor share.
#[derive(Clone, Debug, Default)]
pub struct Display {
    layers: Arc<Mutex<Layers>>,
}

impl Display {
    pub fn lock(&self) -> MutexGuard<'_, Layers> {
        self.layers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Applies the changes of the buffer free event of `layer`.
pub fn apply_event_changes(layer: &mut Layer, mut apply: impl FnMut(EventId, EventChange)) {
    for change in layer.queue.take_event_changes() {
        apply(layer.event, change);
    }
}

/// Adds vi:u to `registry`, with the layers of `display`.
pub fn register(registry: &mut Registry, display: &Display) {
    let display = display.clone();
    registry.register_with(move || ApplicationRoot {
        display: display.clone(),
    });
}

fn input_error(command: &str, request: &Request) -> Error {
    Error::Unsupported(format!(
        "vi {command} with {} bytes of input",
        request.data.len()
    ))
}

fn input_u32(command: &str, request: &Request, offset: usize) -> Result<u32, Error> {
    request
        .bytes::<4>(offset)
        .map(u32::from_le_bytes)
        .ok_or_else(|| input_error(command, request))
}

fn input_u64(command: &str, request: &Request, offset: usize) -> Result<u64, Error> {
    request
        .bytes::<8>(offset)
        .map(u64::from_le_bytes)
        .ok_or_else(|| input_error(command, request))
}

fn reply_u64s(values: &[u64]) -> Reply {
    Reply {
        data: values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect(),
        ..Reply::default()
    }
}

/// The native window parcel of the layer with the binder `binder_id`: the
/// binder object, 0x28 bytes (Ryujinx Parcel.WriteObject, FlatBinderObject):
/// type 2, flags 0, the binder ID (64 bits), a cookie of 0 (64 bits),
/// "dispdrv" and 8 bytes of zeros; then 4 bytes of objects. libnx reads the
/// binder ID at payload offset 8 (vi.c, viCreateLayer).
fn native_window(binder_id: i32) -> Vec<u8> {
    let mut window = ParcelWriter::default();
    window.write_i32(2);
    window.write_i32(0);
    window.write_bytes(&i64::from(binder_id).to_le_bytes());
    window.write_bytes(&0_i64.to_le_bytes());
    window.write_bytes(b"dispdrv\0");
    window.write_bytes(&[0; 8]);
    window.finish(&[0; 4])
}

/// vi:u (IApplicationRootService).
pub struct ApplicationRoot {
    display: Display,
}

impl ApplicationRoot {
    /// GetDisplayService: takes the policy, and gives an
    /// IApplicationDisplayService. Only the application policy may use it
    /// (Ryujinx IApplicationRootService).
    fn display_service(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if input_u32("GetDisplayService", request, 0)? != POLICY_APPLICATION {
            return Ok(Reply::with_result(RESULT_PERMISSION_DENIED));
        }
        context.output_object(Box::new(ApplicationDisplayService {
            display: self.display.clone(),
            open_displays: BTreeSet::new(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for ApplicationRoot {
    const NAME: &'static str = "vi:u";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "GetDisplayService",
        handler: ApplicationRoot::display_service,
    }];
}

/// IApplicationDisplayService.
pub struct ApplicationDisplayService {
    display: Display,
    open_displays: BTreeSet<u64>,
}

impl ApplicationDisplayService {
    /// GetRelayService: gives the binder relay.
    fn relay_service(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(Relay {
            display: self.display.clone(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// OpenDisplay: takes the name of a display in 0x40 bytes, and gives
    /// its ID. An empty name gives InvalidValue, and a display that is open
    /// AlreadyOpened (Ryujinx OpenDisplayImpl).
    fn open_display(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let bytes = request
            .data
            .get(..DISPLAY_NAME_SIZE)
            .ok_or_else(|| input_error("OpenDisplay", request))?;
        let end = bytes
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(bytes.len());
        let name = String::from_utf8_lossy(&bytes[..end]);
        if name.is_empty() {
            return Ok(Reply::with_result(RESULT_INVALID_VALUE));
        }
        if name != DEFAULT_DISPLAY {
            return Err(Error::Unsupported(format!("the vi display \"{name}\"")));
        }
        if !self.open_displays.insert(DEFAULT_DISPLAY_ID) {
            return Ok(Reply::with_result(RESULT_ALREADY_OPENED));
        }
        Ok(reply_u64s(&[DEFAULT_DISPLAY_ID]))
    }

    /// CloseDisplay: takes a display ID. A display that is not open gives
    /// InvalidValue (Ryujinx).
    fn close_display(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let id = input_u64("CloseDisplay", request, 0)?;
        Ok(Reply::with_result(match self.open_displays.remove(&id) {
            true => RESULT_SUCCESS,
            false => RESULT_INVALID_VALUE,
        }))
    }

    /// CreateStrayLayer: takes the layer flags and a display ID, and gives
    /// the layer ID and the size of the native window parcel that it
    /// writes to its receive buffer (`native_window`). Layer IDs start at 1,
    /// after the highest one in use (Ryujinx SurfaceFlinger.CreateLayer).
    fn create_stray_layer(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input_u64("CreateStrayLayer", request, 8)?;
        let buffer = *request.receives.first().ok_or_else(|| {
            Error::Unsupported("vi CreateStrayLayer without a receive buffer".into())
        })?;
        let event = context.create_event();
        let mut layers = self.display.lock();
        let id = layers.layers.keys().next_back().map_or(1, |&id| id + 1);
        let binder_id = layers.next_binder_id;
        layers.next_binder_id += 1;
        let window = native_window(binder_id);
        if (buffer.size as usize) < window.len() {
            return Err(Error::Unsupported(format!(
                "vi CreateStrayLayer with a receive buffer of {:#x} bytes",
                buffer.size
            )));
        }
        context.write(buffer.address, &window)?;
        layers.layers.insert(
            id,
            Layer {
                binder_id,
                queue: BufferQueue::default(),
                event,
            },
        );
        layers.render_layer = Some(id);
        Ok(reply_u64s(&[id, window.len() as u64]))
    }

    /// DestroyStrayLayer: takes a layer ID. A layer that does not exist
    /// gives InvalidValue (Ryujinx SurfaceFlinger.DestroyStrayLayer).
    fn destroy_stray_layer(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let id = input_u64("DestroyStrayLayer", request, 0)?;
        Ok(Reply::with_result(match self.display.lock().remove(id) {
            true => RESULT_SUCCESS,
            false => RESULT_INVALID_VALUE,
        }))
    }

    /// SetLayerScalingMode: takes a scaling mode and a layer ID. The
    /// console's service only converts the mode, and does nothing with the
    /// result (Ryujinx IApplicationDisplayService).
    fn set_layer_scaling_mode(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input_u64("SetLayerScalingMode", request, 8)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for ApplicationDisplayService {
    const NAME: &'static str = "IApplicationDisplayService";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 100,
            name: "GetRelayService",
            handler: ApplicationDisplayService::relay_service,
        },
        Command {
            id: 1010,
            name: "OpenDisplay",
            handler: ApplicationDisplayService::open_display,
        },
        Command {
            id: 1020,
            name: "CloseDisplay",
            handler: ApplicationDisplayService::close_display,
        },
        Command {
            id: 2030,
            name: "CreateStrayLayer",
            handler: ApplicationDisplayService::create_stray_layer,
        },
        Command {
            id: 2031,
            name: "DestroyStrayLayer",
            handler: ApplicationDisplayService::destroy_stray_layer,
        },
        Command {
            id: 2101,
            name: "SetLayerScalingMode",
            handler: ApplicationDisplayService::set_layer_scaling_mode,
        },
    ];
}

/// IHOSBinderDriverRelay: the binder objects of the layers.
pub struct Relay {
    display: Display,
}

fn unknown_binder(command: &str, binder_id: i32) -> Error {
    Error::Unsupported(format!("vi {command} of the unknown binder {binder_id}"))
}

impl Relay {
    /// AdjustRefcount: takes a binder ID, a change and a reference type.
    /// Ryujinx does not count the references; it succeeds.
    fn adjust_refcount(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        input_u32("AdjustRefcount", request, 8)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetNativeHandle: takes a binder ID and a handle type, and gives a
    /// copy handle to the buffer free event of the layer (type 0xf).
    fn native_handle(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let binder_id = input_u32("GetNativeHandle", request, 0)? as i32;
        let handle_type = input_u32("GetNativeHandle", request, 4)?;
        if handle_type != BUFFER_FREE_EVENT {
            return Err(Error::Unimplemented(format!(
                "vi GetNativeHandle type {handle_type:#x}"
            )));
        }
        let event = self
            .display
            .lock()
            .by_binder(binder_id)
            .ok_or_else(|| unknown_binder("GetNativeHandle", binder_id))?
            .event;
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// TransactParcelAuto: takes a binder ID, a transaction code and flags,
    /// the parcel in an auto-select input buffer, and gives the reply
    /// parcel in an auto-select output buffer (libnx display/binder.c,
    /// binderTransactParcel). The rest of the output buffer gets zeros, as
    /// in Ryujinx (IHOSBinderDriver.TransactParcelAuto).
    fn transact_parcel_auto(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let binder_id = input_u32("TransactParcelAuto", request, 0)? as i32;
        let code = input_u32("TransactParcelAuto", request, 4)?;
        let input = auto_select(&request.sends, &request.pointers, 0)
            .ok_or_else(|| Error::Unsupported("vi TransactParcelAuto without a parcel".into()))?;
        let output = auto_select(&request.receives, &request.receive_list, 0).ok_or_else(|| {
            Error::Unsupported("vi TransactParcelAuto without a reply buffer".into())
        })?;
        let mut parcel = vec![0; input.size as usize];
        context.read(input.address, &mut parcel)?;
        let mut layers = self.display.lock();
        let layer = layers
            .by_binder(binder_id)
            .ok_or_else(|| unknown_binder("TransactParcelAuto", binder_id))?;
        let reply = transact(&mut layer.queue, code, &parcel)?;
        apply_event_changes(layer, |event, change| match change {
            EventChange::Signal => context.signal_event(event),
            EventChange::Clear => context.clear_event(event),
        });
        drop(layers);
        let mut bytes = reply.finish(&[]);
        if bytes.len() > output.size as usize {
            return Err(Error::Unsupported(format!(
                "a reply parcel of {:#x} bytes for a buffer of {:#x} bytes",
                bytes.len(),
                output.size
            )));
        }
        bytes.resize(output.size as usize, 0);
        context.write(output.address, &bytes)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for Relay {
    const NAME: &'static str = "IHOSBinderDriverRelay";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "AdjustRefcount",
            handler: Relay::adjust_refcount,
        },
        Command {
            id: 2,
            name: "GetNativeHandle",
            handler: Relay::native_handle,
        },
        Command {
            id: 3,
            name: "TransactParcelAuto",
            handler: Relay::transact_parcel_auto,
        },
    ];
}

/// Writes a fence as Ryujinx writes a strong pointer to it: present (1),
/// then flattened.
fn write_fence(reply: &mut ParcelWriter, fence: &Fence) {
    reply.write_i32(1);
    reply.write_flattened(fence);
}

/// Runs the IGraphicBufferProducer transaction `code` with the parcel
/// `parcel` on `queue`, and gives the reply parcel. The parcel values and
/// the replies are those of libnx (display/buffer_producer.c) and Ryujinx
/// (IGraphicBufferProducer.OnTransact): each reply ends with the status.
pub fn transact(queue: &mut BufferQueue, code: u32, parcel: &[u8]) -> Result<ParcelWriter, Error> {
    let mut input = ParcelReader::new(parcel)?;
    let token = input.read_interface_token()?;
    if token != PRODUCER_INTERFACE {
        return Err(Error::Unsupported(format!(
            "a binder transaction for the interface \"{token}\""
        )));
    }
    let mut reply = ParcelWriter::default();
    let status = match code {
        transaction::REQUEST_BUFFER => {
            let slot = input.read_i32()?;
            let (status, buffer) = queue.request_buffer(slot);
            match buffer {
                Some(buffer) => {
                    reply.write_i32(1);
                    reply.write_flattened(&buffer.flattened);
                }
                None => reply.write_i32(0),
            }
            status
        }
        transaction::DEQUEUE_BUFFER => {
            let is_async = input.read_i32()? != 0;
            let width = input.read_u32()?;
            let height = input.read_u32()?;
            let format = input.read_u32()?;
            let usage = input.read_u32()?;
            let dequeued = queue.dequeue_buffer(is_async, width, height, format, usage)?;
            reply.write_i32(dequeued.slot);
            write_fence(&mut reply, &dequeued.fence);
            dequeued.status
        }
        transaction::QUEUE_BUFFER => {
            let slot = input.read_i32()?;
            let queue_input = QueueInput::parse(input.read_flattened()?)?;
            let (status, output) = queue.queue_buffer(slot, &queue_input);
            reply.write_bytes(&output.to_bytes());
            status
        }
        transaction::CANCEL_BUFFER => {
            let slot = input.read_i32()?;
            let fence = input.read_flattened()?;
            let fence: Fence = fence.try_into().map_err(|_| {
                Error::Unsupported(format!(
                    "a CancelBuffer fence of {:#x} bytes, not {FENCE_SIZE:#x}",
                    fence.len()
                ))
            })?;
            queue.cancel_buffer(slot, fence);
            crate::buffer_queue::status::OK
        }
        transaction::CONNECT => {
            if input.read_i32()? != 0 {
                return Err(Error::Unsupported(
                    "an IGraphicBufferProducer Connect with a listener".into(),
                ));
            }
            let api = input.read_i32()?;
            input.read_i32()?;
            let (status, output) = queue.connect(api);
            reply.write_bytes(&output.to_bytes());
            status
        }
        transaction::DISCONNECT => queue.disconnect(input.read_i32()?),
        transaction::SET_PREALLOCATED_BUFFER => {
            let slot = input.read_i32()?;
            let buffer = match input.read_i32()? {
                0 => None,
                _ => Some(GraphicBuffer::parse(input.read_flattened()?)?),
            };
            queue.set_preallocated_buffer(slot, buffer)
        }
        _ => {
            let name = code
                .checked_sub(1)
                .and_then(|index| transaction::NAMES.get(index as usize))
                .map_or(String::new(), |name| format!(" ({name})"));
            return Err(Error::Unimplemented(format!(
                "IGraphicBufferProducer transaction {code}{name}"
            )));
        }
    };
    reply.write_i32(status);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_queue::status;
    use crate::buffer_queue::tests::flattened_buffer;

    /// A parcel with the interface token, then the values of `write`.
    fn parcel(write: impl FnOnce(&mut ParcelWriter)) -> Vec<u8> {
        let mut writer = ParcelWriter::default();
        writer.write_i32(0x100);
        writer.write_i32(PRODUCER_INTERFACE.len() as i32);
        let units: Vec<u8> = PRODUCER_INTERFACE
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        writer.write_bytes(&units);
        write(&mut writer);
        writer.finish(&[])
    }

    /// The values of a reply parcel, as i32 values.
    fn values(reply: ParcelWriter) -> Vec<i32> {
        let bytes = reply.finish(&[]);
        let (values, _) = bytes[0x10..].as_chunks::<4>();
        values
            .iter()
            .map(|&value| i32::from_le_bytes(value))
            .collect()
    }

    #[test]
    fn transactions_reach_the_queue() {
        let mut queue = BufferQueue::default();
        let connect = parcel(|p| {
            p.write_i32(0);
            p.write_i32(2);
            p.write_i32(0);
        });
        assert_eq!(
            values(transact(&mut queue, transaction::CONNECT, &connect).unwrap()),
            [1, 1, 0, 0, status::OK]
        );
        let buffer = flattened_buffer(16, 8, 1, 0);
        let set = parcel(|p| {
            p.write_i32(0);
            p.write_i32(1);
            p.write_flattened(&buffer);
        });
        assert_eq!(
            values(transact(&mut queue, transaction::SET_PREALLOCATED_BUFFER, &set).unwrap()),
            [status::OK]
        );
        let dequeue = parcel(|p| {
            for value in [1, 16, 8, 1, 0] {
                p.write_i32(value);
            }
        });
        let reply = values(transact(&mut queue, transaction::DEQUEUE_BUFFER, &dequeue).unwrap());
        // The slot, a present fence of 0x24 bytes, and the status.
        assert_eq!(reply[..4], [0, 1, 0x24, 0]);
        assert_eq!(reply.len(), 4 + 9 + 1);
        assert_eq!(reply.last(), Some(&status::OK));
        let request = parcel(|p| p.write_i32(0));
        let reply = transact(&mut queue, transaction::REQUEST_BUFFER, &request)
            .unwrap()
            .finish(&[]);
        let mut reader = ParcelReader::new(&reply).unwrap();
        assert_eq!(reader.read_i32().unwrap(), 1);
        assert_eq!(reader.read_flattened().unwrap(), buffer.as_slice());
        assert_eq!(reader.read_i32().unwrap(), status::OK);
    }

    #[test]
    fn the_native_window_has_the_binder_object() {
        let window = native_window(7);
        assert_eq!(window.len(), 0x3c);
        // Payload size and offset, objects size and offset.
        assert_eq!(
            window[..16],
            [0x28, 0, 0, 0, 0x10, 0, 0, 0, 4, 0, 0, 0, 0x38, 0, 0, 0]
        );
        let mut reader = ParcelReader::new(&window).unwrap();
        assert_eq!(reader.read_i32().unwrap(), 2);
        assert_eq!(reader.read_i32().unwrap(), 0);
        assert_eq!(reader.read_i32().unwrap(), 7);
        assert_eq!(&window[0x28..0x30], b"dispdrv\0");
    }

    #[test]
    fn the_display_shows_another_layer_after_a_destroy() {
        let mut layers = Layers::default();
        for id in 1..=3 {
            let layer = Layer {
                binder_id: id as i32,
                queue: BufferQueue::default(),
                event: EventId(id as u32),
            };
            layers.layers.insert(id, layer);
        }
        layers.render_layer = Some(2);
        assert!(!layers.remove(4));
        assert!(layers.remove(1));
        assert_eq!(layers.render_layer, Some(2));
        assert!(layers.remove(2));
        assert_eq!(layers.render_layer, Some(3));
        assert!(layers.remove(3));
        assert_eq!(layers.render_layer, None);
    }

    #[test]
    fn unknown_transactions_and_interfaces_are_errors() {
        let mut queue = BufferQueue::default();
        let query = parcel(|p| p.write_i32(0));
        let error = transact(&mut queue, 9, &query).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented IGraphicBufferProducer transaction 9 (Query)"
        );
        let mut other = ParcelWriter::default();
        other.write_i32(0x100);
        other.write_i32(1);
        other.write_bytes(&[b'x', 0, 0, 0]);
        assert!(transact(&mut queue, 1, &other.finish(&[])).is_err());
    }
}

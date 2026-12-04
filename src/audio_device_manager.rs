// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio device manager of Switch 2 programs: "auddmg:u"
//! (nn::audio::devmgr::IUserSessionManager) and its user session
//! (nn::audio::devmgr::IUserSession). The interface names are the names of
//! Eglantine (src/core/hle/service/audio/nx2_audio_device_manager.h). The
//! session gives the virtual audio devices, and starts and stops the
//! streams of audsmx:u (`crate::sysmix`). The Switchbrew Audio_services
//! page gives only command IDs, so the meaning of the arguments and the
//! values is not known. Each command gives the answer of Lichii
//! (src/core/hle/service/audio/nx2_audio_device_manager.h,
//! INx2AudioDeviceManagerService and INx2AudioVirtualDeviceManager) and
//! writes a warning. As in Lichii, there is one virtual output device and
//! one virtual input device. A command that Lichii does not answer is not
//! in the table, and gives an error that names it.

use std::time::Duration;

use crate::audio::ACTIVE_CHANNEL_COUNT;
use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Buffer, Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Registry, Service};
use crate::sysmix::{
    Client, Direction, RESULT_NOT_SUPPORTED, SAMPLE_RATE, Streams, input_u32, lichii_reply,
    short_input,
};

/// The size of a device name.
const NAME_SIZE: usize = 0x100;

/// The names of the virtual devices and of the physical devices behind
/// them (Lichii nx2_audio_device_manager.h, INx2AudioVirtualDeviceManager).
const OUTPUT_DEVICE_NAME: &str = "AudioVirtualOutput0";
const INPUT_DEVICE_NAME: &str = "AudioVirtualInput0";
const PHYSICAL_OUTPUT_NAME: &str = "AudioTvOutput";
const PHYSICAL_INPUT_NAME: &str = "AudioBuiltInMicrophone";

/// The size of the property block of GetVirtualOutputDeviceProperties,
/// and the offsets of its fields (Lichii nx2_audio_device_manager.h,
/// GetVirtualOutputDeviceProperties). The physical ID at 0x210 stays 0, as
/// in Lichii.
const PROPERTIES_SIZE: usize = 0x228;
const PROPERTY_NAME: usize = 0;
const PROPERTY_TYPE: usize = 0x100;
const PROPERTY_UNKNOWN: usize = 0x104;
const PROPERTY_CHANNELS: usize = 0x108;
const PROPERTY_SAMPLE_RATE: usize = 0x10c;
const PROPERTY_PHYSICAL_NAME: usize = 0x110;
const PROPERTY_LATENCY: usize = 0x218;
const PROPERTY_DEVICE_ID: usize = 0x220;

/// The values of Lichii at 0x100 (which it calls the type) and at 0x104.
/// Their meaning is not known.
const DEVICE_TYPE: u32 = 3;
const UNKNOWN_VALUE: u32 = 2;

/// The channels of the input device (Lichii: the microphone is stereo).
/// The output device has the channels of the audio output, as Lichii
/// gives them: it says that a game fails when the device and
/// GetActiveChannelCount of IAudioDevice do not agree.
const INPUT_CHANNEL_COUNT: u32 = 2;

/// The latency of the devices (Lichii: 10 ms).
const DEVICE_LATENCY: Duration = Duration::from_millis(10);

/// The direction of the device of a device functionality: input for 2,
/// else output (Lichii nx2_audio_device_manager.h,
/// ListVirtualOutputDevices, GetDefaultVirtualOutputDevice and
/// GetVirtualOutputDeviceProperties).
fn device_direction(functionality: u32) -> Direction {
    Direction::from_id(functionality).unwrap_or(Direction::Output)
}

fn device_name(direction: Direction) -> &'static str {
    match direction {
        Direction::Output => OUTPUT_DEVICE_NAME,
        Direction::Input => INPUT_DEVICE_NAME,
    }
}

/// `name` in `bytes`, with at least one zero byte after it.
fn put_name(bytes: &mut [u8], name: &str) {
    let len = name.len().min(NAME_SIZE - 1).min(bytes.len());
    bytes[..len].copy_from_slice(&name.as_bytes()[..len]);
}

/// Writes `bytes` to `buffer`, as many as fit, as Eden writes an output
/// buffer (HLERequestContext::WriteBuffer).
fn write_fitting(
    context: &mut dyn Context,
    buffer: Option<Buffer>,
    bytes: &[u8],
) -> Result<(), Error> {
    if let Some(buffer) = buffer {
        let len = usize::try_from(buffer.size).map_or(bytes.len(), |size| size.min(bytes.len()));
        context.write(buffer.address, &bytes[..len])?;
    }
    Ok(())
}

/// The name of the call of `request` to the service `S`, for warnings.
fn call<S: Service>(request: &Request) -> String {
    format!("{} {}", S::NAME, request.command)
}

/// Registers auddmg:u, whose devices start and stop `streams`.
pub fn register(registry: &mut Registry, streams: &Streams) {
    let streams = streams.clone();
    registry.register_with(move || UserSessionManager {
        streams: streams.clone(),
    });
}

/// auddmg:u (nn::audio::devmgr::IUserSessionManager).
pub struct UserSessionManager {
    streams: Streams,
}

impl UserSessionManager {
    /// OpenUserSession (0, Eglantine's name): Switchbrew gives a PID, a u32
    /// and a u64 pid_reserved. Lichii does not read them, and gives a user
    /// session (INx2AudioDeviceManagerService::OpenVirtualDeviceManager).
    fn open_user_session(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let state_event = context.create_event();
        context.output_object(Box::new(UserSession {
            streams: self.streams.clone(),
            state_event,
        }));
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_SUCCESS,
            Vec::new(),
        ))
    }
}

impl Service for UserSessionManager {
    const NAME: &'static str = "auddmg:u";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "OpenUserSession (Eglantine's name)",
        handler: UserSessionManager::open_user_session,
    }];
}

/// The user session of auddmg:u (nn::audio::devmgr::IUserSession; Lichii
/// nx2_audio_device_manager.h, INx2AudioVirtualDeviceManager).
pub struct UserSession {
    streams: Streams,
    /// The event of AcquireVirtualOutputDeviceStateEvent, which Smac never
    /// signals: its devices do not change. Lichii does not signal it either.
    state_event: EventId,
}

impl UserSession {
    /// ListVirtualOutputDevices (0): takes a u32 device functionality (1
    /// output, 2 input). Gives a u32 count: 1 if the receive buffer holds a
    /// name of 0x100 bytes, with the name of the virtual device of the
    /// direction in the buffer, else 0.
    fn list_devices(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let direction = device_direction(input_u32(&call, request, 0)?);
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        let count: u32 = match buffer.filter(|buffer| buffer.size >= NAME_SIZE as u64) {
            Some(buffer) => {
                let mut name = [0; NAME_SIZE];
                put_name(&mut name, device_name(direction));
                context.write(buffer.address, &name)?;
                1
            }
            None => 0,
        };
        Ok(lichii_reply(
            context,
            &call,
            RESULT_SUCCESS,
            count.to_le_bytes().to_vec(),
        ))
    }

    /// GetDefaultVirtualOutputDevice (100): takes a u32 device
    /// functionality, and writes the 0x100-byte name of the virtual device
    /// of the direction to the receive buffer, as much as fits.
    fn default_device(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let direction = device_direction(input_u32(&call, request, 0)?);
        let mut name = [0; NAME_SIZE];
        put_name(&mut name, device_name(direction));
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        write_fitting(context, buffer, &name)?;
        Ok(lichii_reply(context, &call, RESULT_SUCCESS, Vec::new()))
    }

    /// IsVirtualOutputDeviceStreamFormatSupported (300): takes a u32 sample
    /// type, u32 channels, a u32 sample rate and a u32 device
    /// functionality, and a name in a buffer, which Lichii does not use.
    /// Gives success if a stream of the functionality takes the format
    /// (`Direction::supports`), else NotSupported.
    fn is_format_supported(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let value = |index: usize| request.bytes::<4>(index * 4).map(u32::from_le_bytes);
        let (Some(sample_type), Some(channels), Some(sample_rate), Some(functionality)) =
            (value(0), value(1), value(2), value(3))
        else {
            return Err(short_input(&call, request, 16));
        };
        let supported = Direction::from_id(functionality)
            .is_some_and(|direction| direction.supports(sample_type, channels, sample_rate));
        let result = if supported {
            RESULT_SUCCESS
        } else {
            RESULT_NOT_SUPPORTED
        };
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }

    /// GetVirtualOutputDeviceProperties (401): takes a u32 device
    /// functionality and the name of a device in a send buffer. Writes the
    /// 0x228-byte property block of the device of the direction to the
    /// receive buffer, as much as fits: the name of the request, or the
    /// name of the virtual device if the request has none, the type, the
    /// channels, the sample rate, the name of the physical device, the u64
    /// latency in nanoseconds, and the device ID, which CreateStream of
    /// audsmx:u takes. Lichii says that a game fails with 0 channels or a
    /// device ID of 0.
    fn properties(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let direction = device_direction(input_u32(&call, request, 0)?);
        let mut block = [0; PROPERTIES_SIZE];
        if let Some(buffer) = auto_select(&request.sends, &request.pointers, 0) {
            let len =
                usize::try_from(buffer.size).map_or(NAME_SIZE - 1, |size| size.min(NAME_SIZE - 1));
            context.read(
                buffer.address,
                &mut block[PROPERTY_NAME..PROPERTY_NAME + len],
            )?;
        }
        if block[PROPERTY_NAME] == 0 {
            put_name(&mut block[PROPERTY_NAME..], device_name(direction));
        }
        let (channels, physical_name) = match direction {
            Direction::Output => (ACTIVE_CHANNEL_COUNT, PHYSICAL_OUTPUT_NAME),
            Direction::Input => (INPUT_CHANNEL_COUNT, PHYSICAL_INPUT_NAME),
        };
        let mut put = |offset: usize, bytes: &[u8]| {
            block[offset..offset + bytes.len()].copy_from_slice(bytes);
        };
        put(PROPERTY_TYPE, &DEVICE_TYPE.to_le_bytes());
        put(PROPERTY_UNKNOWN, &UNKNOWN_VALUE.to_le_bytes());
        put(PROPERTY_CHANNELS, &channels.to_le_bytes());
        put(PROPERTY_SAMPLE_RATE, &SAMPLE_RATE.to_le_bytes());
        put(
            PROPERTY_LATENCY,
            &(DEVICE_LATENCY.as_nanos() as u64).to_le_bytes(),
        );
        put(PROPERTY_DEVICE_ID, &direction.id().to_le_bytes());
        put_name(&mut block[PROPERTY_PHYSICAL_NAME..], physical_name);
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        write_fitting(context, buffer, &block)?;
        Ok(lichii_reply(context, &call, RESULT_SUCCESS, Vec::new()))
    }

    /// AcquireVirtualOutputDeviceStateEvent (500, a name that Lichii
    /// guessed): takes 16 bytes and a name in a buffer, which Lichii does
    /// not use. Gives a copy handle of the state event of the session.
    fn acquire_state_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let mut reply = lichii_reply(context, &call::<Self>(request), RESULT_SUCCESS, Vec::new());
        reply.copy_handles = vec![context.event_handle(self.state_event)?];
        Ok(reply)
    }

    /// AttachStream (700): takes a u32 stream ID, a u32 device
    /// functionality, and a device name in a buffer, which Lichii only
    /// logs. Starts the stream of audsmx:u (`Streams::attach`) and gives the
    /// result.
    fn attach_stream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let id = input_u32(&call, request, 0)?;
        let functionality = input_u32(&call, request, 4)?;
        let result = self.streams.attach(id, functionality, &mut Client(context));
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }

    /// DetachStream (800): takes a u32 stream ID. Stops the stream of
    /// audsmx:u and gives the result.
    fn detach_stream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let id = input_u32(&call, request, 0)?;
        let result = self.streams.set_engaged(id, false, &mut Client(context));
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }
}

impl Service for UserSession {
    const NAME: &'static str = "devmgr::IUserSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "ListVirtualOutputDevices (Lichii's name)",
            handler: UserSession::list_devices,
        },
        Command {
            id: 100,
            name: "GetDefaultVirtualOutputDevice (Lichii's name)",
            handler: UserSession::default_device,
        },
        Command {
            id: 300,
            name: "IsVirtualOutputDeviceStreamFormatSupported (Lichii's name)",
            handler: UserSession::is_format_supported,
        },
        Command {
            id: 401,
            name: "GetVirtualOutputDeviceProperties (Lichii's name)",
            handler: UserSession::properties,
        },
        Command {
            id: 500,
            name: "AcquireVirtualOutputDeviceStateEvent (Lichii's guess)",
            handler: UserSession::acquire_state_event,
        },
        Command {
            id: 700,
            name: "AttachStream (Lichii's name)",
            handler: UserSession::attach_stream,
        },
        Command {
            id: 800,
            name: "DetachStream (Lichii's name)",
            handler: UserSession::detach_stream,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::CURRENT_PROCESS_HANDLE;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

    /// The output buffer, the name buffer and the ring of the tests.
    const OUT: u64 = 0x1000;
    const NAME: u64 = 0x2000;
    const RING: u64 = 0x10_0000;
    const RING_SIZE: u64 = 0x4000;

    fn request(command: u32, data: Vec<u8>) -> Request {
        Request {
            message_type: 4,
            command,
            data,
            ..Request::default()
        }
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    /// `request` with a receive buffer of `size` bytes at `OUT`.
    fn receiving(request: Request, size: u64) -> Request {
        Request {
            receives: vec![Buffer { address: OUT, size }],
            ..request
        }
    }

    fn context() -> TestContext {
        let mut context = TestContext::with_region(OUT, vec![0; 0x400]);
        context.regions.push((NAME, vec![0; 0x100]));
        context.regions.push((RING, vec![0; RING_SIZE as usize]));
        context
    }

    /// The `len` bytes at `address` of the test memory.
    fn bytes(context: &mut TestContext, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        context.read(address, &mut bytes).unwrap();
        bytes
    }

    /// A device manager session with the streams `streams`, as auddmg:u
    /// gives it.
    fn session(context: &mut TestContext, streams: &Streams) -> Box<dyn Session> {
        let mut manager = UserSessionManager {
            streams: streams.clone(),
        };
        let reply = Session::invoke(&mut manager, context, &request(0, vec![0; 16])).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        context.objects.pop().unwrap()
    }

    /// Sends `request` to `session`, and checks that the call writes one
    /// warning.
    fn call(session: &mut Box<dyn Session>, context: &mut TestContext, request: Request) -> Reply {
        let warnings = context.warnings.len();
        let reply = session.invoke(context, &request).unwrap();
        assert_eq!(context.warnings.len(), warnings + 1);
        let start = format!(
            "{} {} has no public documentation",
            session.service_name(),
            request.command
        );
        assert!(context.warnings[warnings].starts_with(&start));
        reply
    }

    /// `name` in 0x100 bytes.
    fn name(name: &str) -> Vec<u8> {
        let mut bytes = name.as_bytes().to_vec();
        bytes.resize(NAME_SIZE, 0);
        bytes
    }

    #[test]
    fn auddmg_u_gives_a_user_session() {
        let mut context = context();
        let session = session(&mut context, &Streams::default());
        assert_eq!(session.service_name(), "devmgr::IUserSession");
        assert!(
            context.warnings[0].starts_with("auddmg:u 0 has no public documentation"),
            "{}",
            context.warnings[0]
        );
        let mut manager = UserSessionManager {
            streams: Streams::default(),
        };
        let error = Session::invoke(&mut manager, &mut context, &request(1, Vec::new()));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented auddmg:u command 1"
        );
    }

    #[test]
    fn the_session_has_one_virtual_device_for_each_direction() {
        let mut context = context();
        let mut session = session(&mut context, &Streams::default());
        for (functionality, device) in [
            (1, OUTPUT_DEVICE_NAME),
            (2, INPUT_DEVICE_NAME),
            (0, OUTPUT_DEVICE_NAME),
        ] {
            let list = receiving(request(0, words(&[functionality])), 0x200);
            let reply = call(&mut session, &mut context, list);
            assert_eq!(reply.data, 1_u32.to_le_bytes());
            assert_eq!(bytes(&mut context, OUT, NAME_SIZE), name(device));
            context.write(OUT, &[0xff; 0x200]).unwrap();
            let default = receiving(request(100, words(&[functionality])), 0x200);
            let reply = call(&mut session, &mut context, default);
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
            assert_eq!(bytes(&mut context, OUT, NAME_SIZE), name(device));
            assert_eq!(bytes(&mut context, OUT + 0x100, 1), [0xff]);
        }
        // A buffer too small for a name gets none.
        context.write(OUT, &[0xff; 0x100]).unwrap();
        let reply = call(
            &mut session,
            &mut context,
            receiving(request(0, words(&[1])), 0xff),
        );
        assert_eq!(reply.data, 0_u32.to_le_bytes());
        assert_eq!(bytes(&mut context, OUT, 1), [0xff]);
        let error = session.invoke(&mut context, &request(0, Vec::new()));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: devmgr::IUserSession 0 with 0 bytes of input, not 4"
        );
    }

    #[test]
    fn the_formats_are_the_formats_of_the_streams() {
        let mut context = context();
        let mut session = session(&mut context, &Streams::default());
        for (format, result) in [
            ([2, 2, 48_000, 1], RESULT_SUCCESS),
            ([5, 6, 48_000, 1], RESULT_SUCCESS),
            ([5, 1, 48_000, 1], RESULT_NOT_SUPPORTED),
            ([2, 1, 48_000, 2], RESULT_SUCCESS),
            ([5, 2, 48_000, 2], RESULT_SUCCESS),
            ([2, 6, 48_000, 2], RESULT_NOT_SUPPORTED),
            ([2, 2, 44_100, 1], RESULT_NOT_SUPPORTED),
            ([3, 2, 48_000, 1], RESULT_NOT_SUPPORTED),
            ([2, 2, 48_000, 3], RESULT_NOT_SUPPORTED),
        ] {
            let reply = call(&mut session, &mut context, request(300, words(&format)));
            assert_eq!(reply, Reply::with_result(result), "{format:?}");
        }
    }

    /// The property block has the values of Lichii: a game fails with 0
    /// channels or a device ID of 0.
    #[test]
    fn the_properties_have_channels_a_latency_and_a_device_id() {
        let mut context = context();
        let mut session = session(&mut context, &Streams::default());
        context.write(NAME, b"MyDevice").unwrap();
        let properties = Request {
            sends: vec![Buffer {
                address: NAME,
                size: 0x100,
            }],
            ..receiving(request(401, words(&[1])), 0x300)
        };
        let reply = call(&mut session, &mut context, properties);
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let block = bytes(&mut context, OUT, PROPERTIES_SIZE);
        let u32_at =
            |offset: usize| u32::from_le_bytes(block[offset..offset + 4].try_into().unwrap());
        assert_eq!(block[..NAME_SIZE], name("MyDevice"));
        assert_eq!(u32_at(0x100), 3);
        assert_eq!(u32_at(0x104), 2);
        assert_eq!(u32_at(0x108), 2);
        assert_eq!(u32_at(0x10c), 48_000);
        assert_eq!(block[0x110..0x210], name("AudioTvOutput"));
        assert_eq!(block[0x210..0x218], [0; 8]);
        assert_eq!(block[0x218..0x220], 10_000_000_u64.to_le_bytes());
        assert_eq!(u32_at(0x220), 1);
        assert_eq!(block[0x224..], [0; 4]);

        // With no name, the block has the name of the virtual device.
        let reply = call(
            &mut session,
            &mut context,
            receiving(request(401, words(&[2])), 0x228),
        );
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let block = bytes(&mut context, OUT, PROPERTIES_SIZE);
        let u32_at =
            |offset: usize| u32::from_le_bytes(block[offset..offset + 4].try_into().unwrap());
        assert_eq!(block[..NAME_SIZE], name("AudioVirtualInput0"));
        assert_eq!(u32_at(0x108), 2);
        assert_eq!(block[0x110..0x210], name("AudioBuiltInMicrophone"));
        assert_eq!(u32_at(0x220), 2);
    }

    /// AttachStream and DetachStream start and stop a stream of audsmx:u,
    /// which the test creates through the services.
    #[test]
    fn attach_starts_a_stream_of_audsmx_u() {
        let mut context = context();
        let streams = Streams::default();
        let mut registry = Registry::default();
        crate::sysmix::register(&mut registry, &streams);
        let mut mixer = registry.open("audsmx:u").unwrap();
        let open = Request {
            copy_handles: vec![CURRENT_PROCESS_HANDLE],
            ..request(0, words(&[1, 0, 0, 0]))
        };
        mixer.invoke(&mut context, &open).unwrap();
        let mut mixer_session = context.objects.pop().unwrap();
        let mut create = words(&[1, 0x24, 0, 0]);
        create.extend(RING.to_le_bytes());
        create.extend(RING_SIZE.to_le_bytes());
        let reply = mixer_session
            .invoke(&mut context, &request(1, create))
            .unwrap();
        assert_eq!(reply.data, 1_u32.to_le_bytes());
        let mut stream = context.objects.pop().unwrap();
        let state = |stream: &mut Box<dyn Session>, context: &mut TestContext| {
            let reply = stream.invoke(context, &request(2, Vec::new())).unwrap();
            u32::from_le_bytes(reply.data.try_into().unwrap())
        };
        let reply = stream
            .invoke(
                &mut context,
                &request(0, words(&[2, 2, 48_000, 1024, 0, 0])),
            )
            .unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(state(&mut stream, &mut context), 1);

        let mut session = session(&mut context, &streams);
        let attach = |id: u32, functionality: u32| request(700, words(&[id, functionality]));
        let reply = call(&mut session, &mut context, attach(1, 2));
        assert_eq!(reply, Reply::with_result(RESULT_NOT_SUPPORTED));
        let reply = call(&mut session, &mut context, attach(5, 1));
        assert_eq!(reply, Reply::with_result(crate::sysmix::RESULT_NOT_FOUND));
        let reply = call(&mut session, &mut context, attach(1, 1));
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(state(&mut stream, &mut context), 2);
        let reply = call(&mut session, &mut context, request(800, words(&[1])));
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(state(&mut stream, &mut context), 1);
        let reply = call(&mut session, &mut context, request(800, words(&[5])));
        assert_eq!(reply, Reply::with_result(crate::sysmix::RESULT_NOT_FOUND));
    }

    #[test]
    fn the_state_event_is_an_event_of_the_session() {
        let mut context = context();
        let mut session = session(&mut context, &Streams::default());
        let reply = call(&mut session, &mut context, request(500, vec![0; 16]));
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.copy_handles, [testing::event_handle(EventId(0))]);
        assert_eq!(context.events, [false]);
    }

    #[test]
    fn a_command_that_lichii_does_not_answer_is_an_error() {
        let mut context = context();
        let mut session = session(&mut context, &Streams::default());
        for command in [200, 600, 900, 1000, 1500, 2301] {
            let error = session.invoke(&mut context, &request(command, vec![0; 16]));
            assert_eq!(
                error.unwrap_err().to_string(),
                format!("unimplemented devmgr::IUserSession command {command}")
            );
        }
    }
}

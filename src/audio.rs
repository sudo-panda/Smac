// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio services: "aud:u", the entry of Switch 2 programs to the
//! audio interfaces (nn::audio::IUserClientSession, "(S2) aud:u" on the
//! Switchbrew Audio_services page), the audio renderer manager that it
//! gives (IAudioRendererManager, the interface of audren:u), and its audio
//! renderers. The renderers play no sound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Buffer, Reply, Request, auto_select};
use crate::kernel::{RESULT_SUCCESS, Task, TaskContext};
use crate::service::{Command, Context, Registry, Service};

/// The time of an audio frame: the renderers of Eden render 240 samples at
/// 48 kHz in each frame (audio_core, TargetSampleCount and
/// TargetSampleRate), and signal their system events after each one.
pub const AUDIO_FRAME_PERIOD: Duration = Duration::from_millis(5);

/// The size of AudioRendererParameterInternal (Eden
/// audio_renderer_parameter.h).
const PARAMETER_SIZE: usize = 0x34;

/// Registers aud:u, and gives the task that signals the system events of
/// the started renderers in each audio frame.
pub fn register(registry: &mut Registry) -> Task {
    let renderers = Renderers::default();
    let service = renderers.clone();
    registry.register_with(move || UserClientSession {
        renderers: service.clone(),
    });
    Box::new(move |context: &mut TaskContext<'_>| {
        for event in renderers.started() {
            context.signal_event(event);
        }
        Ok(())
    })
}

/// The system event and the started flag of each audio renderer.
type RendererList = Vec<(EventId, Arc<AtomicBool>)>;

/// The audio renderers of the process.
#[derive(Clone, Default)]
struct Renderers(Arc<Mutex<RendererList>>);

impl Renderers {
    fn add(&self, event: EventId, started: Arc<AtomicBool>) {
        self.lock().push((event, started));
    }

    /// The events of the started renderers. A renderer that closed holds
    /// its flag no more, and leaves the list.
    fn started(&self) -> Vec<EventId> {
        let mut renderers = self.lock();
        renderers.retain(|(_, started)| Arc::strong_count(started) > 1);
        renderers
            .iter()
            .filter(|(_, started)| started.load(Ordering::Relaxed))
            .map(|&(event, _)| event)
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, RendererList> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// aud:u (nn::audio::IUserClientSession).
#[derive(Default)]
pub struct UserClientSession {
    renderers: Renderers,
}

impl UserClientSession {
    /// Cmd2: no input, gives an IAudioRendererManager (Switchbrew
    /// Audio_services).
    fn audio_renderer_manager(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(AudioRendererManager {
            renderers: self.renderers.clone(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for UserClientSession {
    const NAME: &'static str = "aud:u";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 2,
        name: "Cmd2 (gives IAudioRendererManager)",
        handler: UserClientSession::audio_renderer_manager,
    }];
}

/// The AudioRendererParameterInternal of a renderer (Eden
/// audio_renderer_parameter.h): the fields that Smac uses.
#[derive(Clone, Copy, Debug)]
struct Parameter {
    sample_rate: u32,
    sample_count: u32,
    mix_buffer_count: u32,
    revision: u32,
}

impl Parameter {
    fn parse(command: &str, request: &Request) -> Result<Parameter, Error> {
        let bytes = request.data.get(..PARAMETER_SIZE).ok_or_else(|| {
            Error::Unsupported(format!(
                "IAudioRendererManager {command} with {} bytes of input",
                request.data.len()
            ))
        })?;
        let u32_at =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let parameter = Parameter {
            sample_rate: u32_at(0),
            sample_count: u32_at(4),
            mix_buffer_count: u32_at(8),
            revision: u32_at(0x30),
        };
        if revision_number(parameter.revision).is_none() {
            return Err(Error::Unsupported(format!(
                "IAudioRendererManager {command} with the revision {:#x}",
                parameter.revision
            )));
        }
        Ok(parameter)
    }
}

/// The number of a revision: the bytes "RE", 'V' (or 'v' for Switch 2
/// programs, as Lichii reads it: feature_support.h, IsNativeRevision), and
/// '0' plus the number (Eden feature_support.h, GetRevisionNum).
fn revision_number(revision: u32) -> Option<u32> {
    let [r, e, v, number] = revision.to_le_bytes();
    (r == b'R' && e == b'E' && (v == b'V' || v == b'v') && number >= b'0')
        .then(|| u32::from(number - b'0'))
}

/// IAudioRendererManager (nn::audio::detail::IAudioRendererManager,
/// audren:u on the Switchbrew Audio_services page).
pub struct AudioRendererManager {
    renderers: Renderers,
}

impl AudioRendererManager {
    /// OpenAudioRenderer (0): takes the AudioRendererParameterInternal, the
    /// u64 size of the work buffer, the u64 applet resource user ID, the
    /// PID, and copy handles of the transfer memory of the work buffer and
    /// of the process (Switchbrew Audio_services; Eden
    /// audio_renderer_manager.cpp). Gives an IAudioRenderer. The renderers
    /// of Smac play no sound and use no work buffer.
    fn open_audio_renderer(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let parameter = Parameter::parse("OpenAudioRenderer", request)?;
        let event = context.create_event();
        let started = Arc::new(AtomicBool::new(false));
        self.renderers.add(event, started.clone());
        context.output_object(Box::new(AudioRenderer {
            parameter,
            event,
            started,
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetWorkBufferSize (1): takes the AudioRendererParameterInternal and
    /// gives the u64 size of the work buffer of a renderer. The formula of
    /// the console has no public source; Smac gives the size of Ryujinx
    /// (audio_work_buffer.rs), which counts the structures of the console.
    /// The renderers of Smac use no work buffer.
    fn get_work_buffer_size(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        Parameter::parse("GetWorkBufferSize", request)?;
        let parameter = crate::audio_work_buffer::AudioRendererParameter::parse(&request.data)
            .expect("Parameter::parse checked the size");
        let size = crate::audio_work_buffer::work_buffer_size(&parameter);
        Ok(Reply {
            data: size.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

impl AudioRendererManager {
    /// GetAudioDeviceServiceWithRevisionInfo (4, [4.0.0+]): takes a u32
    /// revision and the u64 applet resource user ID (Eden
    /// audio_renderer_manager.cpp), and gives an IAudioDevice.
    fn get_audio_device_service_with_revision_info(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let event = context.create_event();
        context.output_object(Box::new(AudioDevice { event }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for AudioRendererManager {
    const NAME: &'static str = "IAudioRendererManager";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "OpenAudioRenderer",
            handler: AudioRendererManager::open_audio_renderer,
        },
        Command {
            id: 1,
            name: "GetWorkBufferSize",
            handler: AudioRendererManager::get_work_buffer_size,
        },
        Command {
            id: 4,
            name: "GetAudioDeviceServiceWithRevisionInfo",
            handler: AudioRendererManager::get_audio_device_service_with_revision_info,
        },
    ];
}

/// The size of an AudioDeviceName (Eden audio_device.h).
const DEVICE_NAME_SIZE: usize = 0x100;

/// The names of the audio devices of a revision with USB output (Eden
/// audio_device.cpp, usb_device_names).
const DEVICE_NAMES: [&str; 4] = [
    "AudioStereoJackOutput",
    "AudioBuiltInSpeakerOutput",
    "AudioTvOutput",
    "AudioUsbDeviceOutput",
];

/// The names of the audio output devices (Eden audio_device.cpp,
/// output_device_names).
const OUTPUT_DEVICE_NAMES: [&str; 3] = [
    "AudioBuiltInSpeakerOutput",
    "AudioTvOutput",
    "AudioExternalOutput",
];

/// The device that Eden names as active (audio_device.cpp,
/// GetActiveAudioDeviceNameAuto).
const ACTIVE_DEVICE_NAME: &str = "AudioTvOutput";

/// The channels of the output (Eden sink.h, the default system_channels).
const ACTIVE_CHANNEL_COUNT: u32 = 2;

/// IAudioDevice (nn::audio::detail::IAudioDevice, Switchbrew
/// Audio_services): the audio output devices, as Eden gives them
/// (audio_device.cpp). The volumes change nothing: Smac plays no sound.
pub struct AudioDevice {
    event: EventId,
}

impl AudioDevice {
    /// Writes `names`, 0x100 bytes each, to `buffer`, as many as fit, and
    /// gives the s32 count of the names that it wrote.
    fn write_names(
        context: &mut dyn Context,
        buffer: Option<Buffer>,
        names: &[&str],
    ) -> Result<Reply, Error> {
        let fit = buffer.map_or(0, |buffer| buffer.size as usize / DEVICE_NAME_SIZE);
        let count = fit.min(names.len());
        if let Some(buffer) = buffer.filter(|_| count > 0) {
            let mut bytes = vec![0; count * DEVICE_NAME_SIZE];
            for (name, slot) in names.iter().zip(bytes.chunks_mut(DEVICE_NAME_SIZE)) {
                slot[..name.len()].copy_from_slice(name.as_bytes());
            }
            context.write(buffer.address, &bytes)?;
        }
        Ok(Reply {
            data: (count as u32).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// ListAudioDeviceName (0) and ListAudioDeviceNameAuto (6).
    fn list_device_names(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        AudioDevice::write_names(context, buffer, &DEVICE_NAMES)
    }

    /// ListAudioOutputDeviceName (14).
    fn list_output_device_names(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        AudioDevice::write_names(context, buffer, &OUTPUT_DEVICE_NAMES)
    }

    /// GetActiveAudioDeviceName (3), GetActiveAudioDeviceNameAuto (10) and
    /// GetActiveAudioOutputDeviceName (13): one name, with no count.
    fn active_device_name(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = auto_select(&request.receives, &request.receive_list, 0);
        AudioDevice::write_names(context, buffer, &[ACTIVE_DEVICE_NAME])?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetAudioDeviceOutputVolume (1), SetAudioDeviceOutputVolumeAuto (7)
    /// and SetAudioDeviceOutputVolumeAutoTuneEnabled (19).
    fn set(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetAudioDeviceOutputVolume (2) and GetAudioDeviceOutputVolumeAuto
    /// (8): an f32 volume of 1.
    fn volume(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(1.0_f32.to_bits())
    }

    /// GetActiveChannelCount (5).
    fn active_channel_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(ACTIVE_CHANNEL_COUNT)
    }

    /// IsAudioDeviceOutputVolumeAutoTuneEnabled (20): false.
    fn auto_tune_enabled(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![0],
            ..Reply::default()
        })
    }

    /// QueryAudioDeviceSystemEvent (4), signaled, as Eden gives it, and
    /// QueryAudioDeviceInputEvent (11) and QueryAudioDeviceOutputEvent (12),
    /// the same event.
    fn event(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        if request.command == 4 {
            context.signal_event(self.event);
        }
        Ok(Reply {
            copy_handles: vec![context.event_handle(self.event)?],
            ..Reply::default()
        })
    }
}

impl Service for AudioDevice {
    const NAME: &'static str = "IAudioDevice";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "ListAudioDeviceName",
            handler: AudioDevice::list_device_names,
        },
        Command {
            id: 1,
            name: "SetAudioDeviceOutputVolume",
            handler: AudioDevice::set,
        },
        Command {
            id: 2,
            name: "GetAudioDeviceOutputVolume",
            handler: AudioDevice::volume,
        },
        Command {
            id: 3,
            name: "GetActiveAudioDeviceName",
            handler: AudioDevice::active_device_name,
        },
        Command {
            id: 4,
            name: "QueryAudioDeviceSystemEvent",
            handler: AudioDevice::event,
        },
        Command {
            id: 5,
            name: "GetActiveChannelCount",
            handler: AudioDevice::active_channel_count,
        },
        Command {
            id: 6,
            name: "ListAudioDeviceNameAuto",
            handler: AudioDevice::list_device_names,
        },
        Command {
            id: 7,
            name: "SetAudioDeviceOutputVolumeAuto",
            handler: AudioDevice::set,
        },
        Command {
            id: 8,
            name: "GetAudioDeviceOutputVolumeAuto",
            handler: AudioDevice::volume,
        },
        Command {
            id: 10,
            name: "GetActiveAudioDeviceNameAuto",
            handler: AudioDevice::active_device_name,
        },
        Command {
            id: 11,
            name: "QueryAudioDeviceInputEvent",
            handler: AudioDevice::event,
        },
        Command {
            id: 12,
            name: "QueryAudioDeviceOutputEvent",
            handler: AudioDevice::event,
        },
        Command {
            id: 13,
            name: "GetActiveAudioOutputDeviceName",
            handler: AudioDevice::active_device_name,
        },
        Command {
            id: 14,
            name: "ListAudioOutputDeviceName",
            handler: AudioDevice::list_output_device_names,
        },
        Command {
            id: 19,
            name: "SetAudioDeviceOutputVolumeAutoTuneEnabled",
            handler: AudioDevice::set,
        },
        Command {
            id: 20,
            name: "IsAudioDeviceOutputVolumeAutoTuneEnabled",
            handler: AudioDevice::auto_tune_enabled,
        },
    ];
}

/// IAudioRenderer (nn::audio::detail::IAudioRenderer, Switchbrew
/// Audio_services).
pub struct AudioRenderer {
    parameter: Parameter,
    event: EventId,
    started: Arc<AtomicBool>,
}

impl AudioRenderer {
    fn reply_u32(value: u32) -> Result<Reply, Error> {
        Ok(Reply {
            data: value.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetSampleRate (0): the u32 sample rate of the parameter.
    fn get_sample_rate(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.parameter.sample_rate)
    }

    /// GetSampleCount (1): the u32 sample count of the parameter.
    fn get_sample_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.parameter.sample_count)
    }

    /// GetMixBufferCount (2): the u32 mix buffer count of the parameter.
    fn get_mix_buffer_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.parameter.mix_buffer_count)
    }

    /// GetState (3): a u32, 0 for a started renderer and 1 for a stopped
    /// one (Eden audio_renderer.cpp, GetState).
    fn get_state(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(u32::from(!self.started.load(Ordering::Relaxed)))
    }

    /// Start (5): the system event comes in each audio frame.
    fn start(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        self.started.store(true, Ordering::Relaxed);
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Stop (6).
    fn stop(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        self.started.store(false, Ordering::Relaxed);
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// QuerySystemEvent (7): a copy handle of the event that comes after
    /// each audio frame of a started renderer.
    fn query_system_event(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            copy_handles: vec![context.event_handle(self.event)?],
            ..Reply::default()
        })
    }
}

impl Service for AudioRenderer {
    const NAME: &'static str = "IAudioRenderer";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetSampleRate",
            handler: AudioRenderer::get_sample_rate,
        },
        Command {
            id: 1,
            name: "GetSampleCount",
            handler: AudioRenderer::get_sample_count,
        },
        Command {
            id: 2,
            name: "GetMixBufferCount",
            handler: AudioRenderer::get_mix_buffer_count,
        },
        Command {
            id: 3,
            name: "GetState",
            handler: AudioRenderer::get_state,
        },
        Command {
            id: 5,
            name: "Start",
            handler: AudioRenderer::start,
        },
        Command {
            id: 6,
            name: "Stop",
            handler: AudioRenderer::stop,
        },
        Command {
            id: 7,
            name: "QuerySystemEvent",
            handler: AudioRenderer::query_system_event,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    fn request(command: u32, data: Vec<u8>) -> Request {
        Request {
            message_type: 4,
            command,
            data,
            ..Request::default()
        }
    }

    /// A parameter of 48 kHz, 240 samples, 4 mix buffers and the revision
    /// `revision`.
    fn parameter(revision: &[u8; 4]) -> Vec<u8> {
        let mut data = vec![0; 0x48];
        data[0..4].copy_from_slice(&48_000_u32.to_le_bytes());
        data[4..8].copy_from_slice(&240_u32.to_le_bytes());
        data[8..12].copy_from_slice(&4_u32.to_le_bytes());
        data[0x30..0x34].copy_from_slice(revision);
        data
    }

    #[test]
    fn aud_u_gives_the_audio_renderer_manager() {
        let mut context = TestContext::default();
        let reply = Session::invoke(
            &mut UserClientSession::default(),
            &mut context,
            &request(2, Vec::new()),
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.objects[0].service_name(), "IAudioRendererManager");
    }

    #[test]
    fn revisions_have_numbers() {
        assert_eq!(revision_number(u32::from_le_bytes(*b"REV9")), Some(9));
        assert_eq!(revision_number(u32::from_le_bytes(*b"REv@")), Some(16));
        assert_eq!(revision_number(u32::from_le_bytes(*b"XEV1")), None);
    }

    /// A renderer gives its parameter and state, and the task signals its
    /// event while it is started.
    #[test]
    fn a_renderer_starts_and_stops() {
        let mut context = TestContext::default();
        let renderers = Renderers::default();
        let mut manager = AudioRendererManager {
            renderers: renderers.clone(),
        };
        let size =
            Session::invoke(&mut manager, &mut context, &request(1, parameter(b"REv@"))).unwrap();
        assert_eq!(size.data, 0x4000_u64.to_le_bytes());
        assert!(
            Session::invoke(&mut manager, &mut context, &request(1, parameter(b"XXXX"))).is_err()
        );
        Session::invoke(&mut manager, &mut context, &request(0, parameter(b"REv@"))).unwrap();
        let mut renderer = context.objects.remove(0);
        let mut call = |context: &mut TestContext, command| {
            let reply = renderer
                .invoke(context, &request(command, Vec::new()))
                .unwrap();
            reply
                .data
                .get(..4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        };
        assert_eq!(call(&mut context, 0), Some(48_000));
        assert_eq!(call(&mut context, 1), Some(240));
        assert_eq!(call(&mut context, 2), Some(4));
        assert_eq!(call(&mut context, 3), Some(1));
        assert!(renderers.started().is_empty());
        call(&mut context, 5);
        assert_eq!(call(&mut context, 3), Some(0));
        assert_eq!(renderers.started().len(), 1);
        call(&mut context, 6);
        assert!(renderers.started().is_empty());
        // A closed renderer leaves the list.
        drop(call);
        drop(renderer);
        renderers.started();
        assert!(renderers.lock().is_empty());
    }
}

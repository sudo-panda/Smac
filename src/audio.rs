// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio services: "aud:u", the entry of Switch 2 programs to the
//! audio interfaces (nn::audio::IUserClientSession, "(S2) aud:u" on the
//! Switchbrew Audio_services page), the audio renderer manager that it
//! gives (IAudioRendererManager, the interface of audren:u), and its audio
//! renderers. The renderers play no sound.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::audio_update::{RendererConfig, RendererError, RendererState};
use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Buffer, Reply, Request, auto_select};
use crate::kernel::{RESULT_SUCCESS, Task, TaskContext};
use crate::service::{Command, Context, Registry, STUB_REPLY_ZEROED_SIZE, Service, undocumented};

/// The time of an audio frame: the renderers of Eden render 240 samples at
/// 48 kHz in each frame (audio_core, TargetSampleCount and
/// TargetSampleRate), and signal their system events after each one.
pub const AUDIO_FRAME_PERIOD: Duration = Duration::from_millis(5);

/// Registers aud:u, auddmg:u and audsmx:u, and gives the task of each audio
/// frame: it renders an audio frame of each started renderer and signals
/// its system event, and moves the frames of the sysmix streams
/// (`crate::sysmix`).
pub fn register(registry: &mut Registry) -> Task {
    let renderers = Renderers::default();
    let service = renderers.clone();
    registry.register_with(move || UserClientSession {
        renderers: service.clone(),
    });
    let streams = crate::sysmix::Streams::default();
    crate::sysmix::register(registry, &streams);
    crate::audio_device_manager::register(registry, &streams);
    Box::new(move |context: &mut TaskContext<'_>| {
        for event in renderers.render_frame() {
            context.signal_event(event);
        }
        streams.pump(context);
        Ok(())
    })
}

/// The system event and the state of each audio renderer.
type RendererList = Vec<(EventId, Arc<Mutex<RendererState>>)>;

/// The audio renderers of the process.
#[derive(Clone, Default)]
struct Renderers(Arc<Mutex<RendererList>>);

impl Renderers {
    fn add(&self, event: EventId, state: Arc<Mutex<RendererState>>) {
        self.lock().push((event, state));
    }

    /// Renders an audio frame of each started renderer, and gives their
    /// events. A renderer that closed holds its state no more, and leaves
    /// the list.
    fn render_frame(&self) -> Vec<EventId> {
        let mut renderers = self.lock();
        renderers.retain(|(_, state)| Arc::strong_count(state) > 1);
        let mut events = Vec::new();
        for (event, state) in renderers.iter() {
            let mut state = lock(state);
            if state.is_active() {
                state.render_frame();
                events.push(*event);
            }
        }
        events
    }

    fn lock(&self) -> MutexGuard<'_, RendererList> {
        lock(&self.0)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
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

/// The AudioRendererParameterInternal of `command`, with a revision that
/// the renderer knows (audio_update.rs, revision_number).
fn parameter(command: &str, request: &Request) -> Result<RendererConfig, Error> {
    let config = RendererConfig::parse(&request.data).ok_or_else(|| {
        Error::Unsupported(format!(
            "IAudioRendererManager {command} with {} bytes of input",
            request.data.len()
        ))
    })?;
    if crate::audio_update::revision_number(config.revision).is_none() {
        return Err(Error::Unsupported(format!(
            "IAudioRendererManager {command} with the revision {:#x}",
            config.revision
        )));
    }
    Ok(config)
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
        let config = parameter("OpenAudioRenderer", request)?;
        let state = match RendererState::new(config) {
            Ok(state) => Arc::new(Mutex::new(state)),
            Err(RendererError::Result(result)) => return Ok(Reply::with_result(result)),
            Err(RendererError::Unsupported(what)) => return Err(Error::Unsupported(what)),
        };
        let event = context.create_event();
        self.renderers.add(event, state.clone());
        context.output_object(Box::new(AudioRenderer {
            state,
            event,
            voice_drop_parameter: DEFAULT_VOICE_DROP_PARAMETER,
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
        parameter("GetWorkBufferSize", request)?;
        let parameter = crate::audio_work_buffer::AudioRendererParameter::parse(&request.data)
            .expect("parameter checked the size");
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
        let notification = context.create_event();
        context.output_object(Box::new(AudioDevice {
            event,
            notification,
        }));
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
pub(crate) const ACTIVE_CHANNEL_COUNT: u32 = 2;

/// IAudioDevice (nn::audio::detail::IAudioDevice, Switchbrew
/// Audio_services): the audio output devices, as Eden gives them
/// (audio_device.cpp). The volumes change nothing: Smac plays no sound.
pub struct AudioDevice {
    event: EventId,
    /// The event of the device notifications, which Smac never signals.
    notification: EventId,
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

    /// AcquireAudioInputDeviceNotification (15) and
    /// AcquireAudioOutputDeviceNotification (17), [17.0.0+]: Switchbrew gives
    /// no arguments. Lichii and Eglantine read a u64 whose meaning they do
    /// not know and give a copy handle of a notification event
    /// (audio_device.cpp, AcquireAudioDeviceNotification); Smac does the
    /// same, with a warning.
    /// The devices of Smac do not change, so the event never comes.
    fn acquire_notification(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let name = format!("IAudioDevice {}", request.command);
        let mut reply = undocumented(context, &name, Vec::new())?;
        reply.copy_handles = vec![context.event_handle(self.notification)?];
        Ok(reply)
    }

    /// ReleaseAudioInputDeviceNotification (16) and
    /// ReleaseAudioOutputDeviceNotification (18), [17.0.0+]: Lichii and
    /// Eglantine read a u64 whose meaning they do not know and give
    /// success.
    fn release_notification(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        undocumented(
            context,
            &format!("IAudioDevice {}", request.command),
            Vec::new(),
        )
    }

    /// IsActiveOutputDeviceEstimatedLowLatency (21, [21.0.0+]): Lichii and
    /// Eglantine give a reply of zeros (audio_device.cpp, StubReplyZeroed),
    /// with no known meaning.
    fn is_low_latency(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "IAudioDevice 21", vec![0; STUB_REPLY_ZEROED_SIZE])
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
            id: 15,
            name: "AcquireAudioInputDeviceNotification",
            handler: AudioDevice::acquire_notification,
        },
        Command {
            id: 16,
            name: "ReleaseAudioInputDeviceNotification",
            handler: AudioDevice::release_notification,
        },
        Command {
            id: 17,
            name: "AcquireAudioOutputDeviceNotification",
            handler: AudioDevice::acquire_notification,
        },
        Command {
            id: 18,
            name: "ReleaseAudioOutputDeviceNotification",
            handler: AudioDevice::release_notification,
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
        Command {
            id: 21,
            name: "IsActiveOutputDeviceEstimatedLowLatency",
            handler: AudioDevice::is_low_latency,
        },
    ];
}

/// IAudioRenderer (nn::audio::detail::IAudioRenderer, Switchbrew
/// Audio_services): a renderer of audio_update.rs, which plays no sound.
pub struct AudioRenderer {
    state: Arc<Mutex<RendererState>>,
    event: EventId,
    /// The parameter of SetVoiceDropParameter, which the null renderer does
    /// not use: it drops no voices.
    voice_drop_parameter: f32,
}

/// The voice drop parameter of a new renderer (Eden audio_core/renderer/
/// system.h, drop_voice_param).
const DEFAULT_VOICE_DROP_PARAMETER: f32 = 1.0;

impl AudioRenderer {
    fn reply_u32(value: u32) -> Result<Reply, Error> {
        Ok(Reply {
            data: value.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    fn config(&self) -> RendererConfig {
        *lock(&self.state).config()
    }

    /// GetSampleRate (0): the u32 sample rate of the parameter.
    fn get_sample_rate(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.config().sample_rate)
    }

    /// GetSampleCount (1): the u32 sample count of the parameter.
    fn get_sample_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.config().sample_count)
    }

    /// GetMixBufferCount (2): the u32 mix buffer count of the parameter.
    fn get_mix_buffer_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.config().mix_buffer_count)
    }

    /// GetState (3): a u32, 0 for a started renderer and 1 for a stopped
    /// one (Eden audio_renderer.cpp, GetState).
    fn get_state(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(u32::from(!lock(&self.state).is_active()))
    }

    /// RequestUpdate (4) and RequestUpdateAuto (10, [3.0.0+]): the input in
    /// the first send buffer, and the output and the performance data in
    /// the first and the second receive buffers (map alias buffers for 4,
    /// auto-select buffers for 10; Eden audio_renderer.cpp). After a
    /// successful update the system event is clear, as Ryujinx clears it
    /// (AudioRenderSystem.cs, Update).
    fn request_update(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let input_buffer = auto_select(&request.sends, &request.pointers, 0);
        let output_buffer = auto_select(&request.receives, &request.receive_list, 0);
        let performance_buffer = auto_select(&request.receives, &request.receive_list, 1);
        let size = |buffer: Option<Buffer>| buffer.map_or(0, |buffer| buffer.size as usize);
        let mut input = vec![0; size(input_buffer)];
        if let Some(buffer) = input_buffer {
            context.read(buffer.address, &mut input)?;
        }
        let mut output = vec![0; size(output_buffer)];
        let mut performance = vec![0; size(performance_buffer)];
        let result = lock(&self.state).update(&input, &mut output, &mut performance);
        if let Some(buffer) = output_buffer {
            context.write(buffer.address, &output)?;
        }
        if let Some(buffer) = performance_buffer {
            context.write(buffer.address, &performance)?;
        }
        match result {
            Ok(()) => {
                context.clear_event(self.event);
                Ok(Reply::with_result(RESULT_SUCCESS))
            }
            Err(RendererError::Result(result)) => Ok(Reply::with_result(result)),
            Err(RendererError::Unsupported(what)) => Err(Error::Unsupported(what)),
        }
    }

    /// Start (5): the renderer renders an audio frame in each period, and
    /// its system event comes after each one.
    fn start(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        lock(&self.state).start();
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Stop (6).
    fn stop(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        lock(&self.state).stop();
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetVoiceDropParameter (12, [15.0.0+]): takes an f32 (Eden
    /// audio_renderer.cpp).
    fn set_voice_drop_parameter(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let bits = request.bytes::<4>(0).ok_or_else(|| {
            Error::Unsupported("IAudioRenderer SetVoiceDropParameter with no input".to_string())
        })?;
        self.voice_drop_parameter = f32::from_le_bytes(bits);
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetVoiceDropParameter (13, [15.0.0+]): the f32 of
    /// SetVoiceDropParameter.
    fn get_voice_drop_parameter(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        AudioRenderer::reply_u32(self.voice_drop_parameter.to_bits())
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
            id: 4,
            name: "RequestUpdate",
            handler: AudioRenderer::request_update,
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
        Command {
            id: 10,
            name: "RequestUpdateAuto",
            handler: AudioRenderer::request_update,
        },
        Command {
            id: 12,
            name: "SetVoiceDropParameter",
            handler: AudioRenderer::set_voice_drop_parameter,
        },
        Command {
            id: 13,
            name: "GetVoiceDropParameter",
            handler: AudioRenderer::get_voice_drop_parameter,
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

    /// The device notifications and the low latency query, which have no
    /// public documentation, give the values of Lichii and Eglantine with a
    /// warning each.
    #[test]
    fn the_audio_device_answers_its_undocumented_commands() {
        let mut context = TestContext::default();
        let mut manager = AudioRendererManager {
            renderers: Renderers::default(),
        };
        let mut data = u32::from_le_bytes(*b"REv@").to_le_bytes().to_vec();
        data.extend([0; 12]);
        Session::invoke(&mut manager, &mut context, &request(4, data)).unwrap();
        let mut device = context.objects.remove(0);
        let reply = device
            .invoke(&mut context, &request(17, vec![0; 8]))
            .unwrap();
        assert_eq!(reply.copy_handles.len(), 1);
        let reply = device
            .invoke(&mut context, &request(18, vec![0; 8]))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let reply = device
            .invoke(&mut context, &request(21, Vec::new()))
            .unwrap();
        assert_eq!(reply.data, vec![0; STUB_REPLY_ZEROED_SIZE]);
        assert_eq!(context.warnings.len(), 3);
    }

    /// SetVoiceDropParameter (12) keeps the f32 that GetVoiceDropParameter
    /// (13) gives; a new renderer has 1.0 (Eden system.h).
    #[test]
    fn a_renderer_keeps_its_voice_drop_parameter() {
        let mut context = TestContext::default();
        let mut manager = AudioRendererManager {
            renderers: Renderers::default(),
        };
        Session::invoke(&mut manager, &mut context, &request(0, parameter(b"REv@"))).unwrap();
        let mut renderer = context.objects.remove(0);
        let reply = renderer
            .invoke(&mut context, &request(13, Vec::new()))
            .unwrap();
        assert_eq!(reply.data, 1.0_f32.to_bits().to_le_bytes());
        renderer
            .invoke(&mut context, &request(12, 0.5_f32.to_le_bytes().to_vec()))
            .unwrap();
        let reply = renderer
            .invoke(&mut context, &request(13, Vec::new()))
            .unwrap();
        assert_eq!(reply.data, 0.5_f32.to_bits().to_le_bytes());
    }

    /// RequestUpdate (4) runs an update of the renderer state: an update
    /// that changes nothing gives the header with the revision.
    #[test]
    fn a_renderer_updates() {
        let mut context = TestContext::default();
        let mut manager = AudioRendererManager {
            renderers: Renderers::default(),
        };
        Session::invoke(&mut manager, &mut context, &request(0, parameter(b"REv@"))).unwrap();
        let mut renderer = context.objects.remove(0);
        let config = RendererConfig::parse(&parameter(b"REv@")).unwrap();
        let input = crate::audio_update::tests::empty_update(config);
        let input_size = input.len() as u64;
        context.regions = vec![(0x1000, input), (0x8000, vec![0xaa; 0x400])];
        let reply = renderer
            .invoke(
                &mut context,
                &Request {
                    message_type: 4,
                    command: 4,
                    sends: vec![Buffer {
                        address: 0x1000,
                        size: input_size,
                    }],
                    receives: vec![Buffer {
                        address: 0x8000,
                        size: 0x400,
                    }],
                    ..Request::default()
                },
            )
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let mut revision = [0; 4];
        context.read(0x8000, &mut revision).unwrap();
        assert_eq!(&revision, b"REv@");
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
        assert!(renderers.render_frame().is_empty());
        call(&mut context, 5);
        assert_eq!(call(&mut context, 3), Some(0));
        assert_eq!(renderers.render_frame().len(), 1);
        call(&mut context, 6);
        assert!(renderers.render_frame().is_empty());
        // A closed renderer leaves the list.
        drop(call);
        drop(renderer);
        renderers.render_frame();
        assert!(renderers.lock().is_empty());
    }
}

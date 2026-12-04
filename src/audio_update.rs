// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// The formats of the update data and the rules of the renderer are ported
// from Ryujinx (https://git.ryujinx.app/projects/Ryubing.git:
// src/Ryujinx.Audio/Renderer), under its license:
//
// MIT License
//
// Copyright (c) Ryujinx Team and Contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! The state of an audio renderer that plays no sound: RequestUpdate, and
//! the audio frames of its DSP.
//!
//! RequestUpdate takes the objects of the program (memory pools, voices,
//! effects, splitters, mixes, sinks) and gives their status: the states of
//! the memory pools, the played samples and consumed wave buffers of the
//! voices, the states of the effects, the write offsets of the circular
//! buffer sinks, the errors of the update and the count of rendered
//! frames. Smac keeps the state that this status depends on, and nothing
//! that only the sound depends on (volumes, filters, mix routes).
//!
//! An audio frame does the command generation and the DSP work of the
//! console. The DSP reads no samples: each playing voice moves through its
//! wave buffers at its rate, and marks them consumed, as the DSP of the
//! console does. As on the console, the status that an update gives is
//! the state of the DSP at the start of the last frame.
//!
//! The formats and the rules are a port of Ryujinx (Renderer/Server:
//! StateUpdater.cs, AudioRenderSystem.cs, BehaviourInfo.cs, MemoryPool,
//! Voice, Effect, Mix, Sink, Splitter; Renderer/Dsp/DataSourceHelper.cs),
//! with these changes:
//!
//! - The revision of an update must have the number of the revision of the
//!   renderer; the letter can be 'V' or 'v' (Lichii info_updater.cpp,
//!   UpdateBehaviorInfo). Revision 16 (Switch 2 programs) has the features
//!   of revision 15, and a voice in use with a crossfade curve gives
//!   InvalidUpdateInfo (Lichii info_updater.cpp, UpdateVoices).
//! - The fraction of a voice is fixed point with 15 fraction bits, as Eden
//!   keeps it (decode.cpp, DecodeFromWaveBuffers); Ryujinx uses an f32.
//! - Input on which Ryujinx throws gives an error: InvalidUpdateInfo for
//!   input out of range, and `Unsupported` for values that no source
//!   documents (an unknown effect type, for example).
//! - The renderer keeps no performance history: each update gives a
//!   history size of 0.
//! - The mixes are not sorted. The order only changes the sound, but Smac
//!   also does not detect the loops of mixes and splitters that give
//!   InvalidMixSorting on the console.

use std::fmt;

/// The audio result codes (module 153) that the renderer gives (Ryujinx
/// ResultCode.cs).
pub const RESULT_OPERATION_FAILED: u32 = (2 << 9) | 153;
pub const RESULT_INVALID_UPDATE_INFO: u32 = (41 << 9) | 153;
pub const RESULT_INVALID_ADDRESS_INFO: u32 = (42 << 9) | 153;

/// The newest revision that Smac knows: the revision of Switch 2 programs.
pub const NEWEST_REVISION: u32 = 16;

/// The first revisions of the features (Ryujinx BehaviourInfo.cs; Lichii
/// feature_support.h for revision 16).
const SPLITTER_REVISION: u32 = 2;
const ADPCM_CONTEXT_REVISION: u32 = 2;
const FLUSH_REVISION: u32 = 5;
const DECODING_BEHAVIOUR_REVISION: u32 = 5;
const ELAPSED_FRAME_COUNT_REVISION: u32 = 5;
const PERFORMANCE_2_REVISION: u32 = 5;
const DIRTY_MIX_REVISION: u32 = 7;
const WAVE_BUFFER_2_REVISION: u32 = 8;
const EFFECT_2_REVISION: u32 = 9;
const VOICE_2_REVISION: u32 = 15;
const CROSSFADE_REVISION: u32 = 16;

/// The sizes of the parts of the update data.
const HEADER_SIZE: usize = 0x40;
const BEHAVIOUR_SIZE: usize = 0x10;
const BEHAVIOUR_STATUS_SIZE: usize = 0xB0;
const POOL_SIZE: usize = 0x20;
const POOL_STATUS_SIZE: usize = 0x10;
const CHANNEL_RESOURCE_SIZE: usize = 0x70;
const VOICE_1_SIZE: usize = 0x170;
const VOICE_2_SIZE: usize = 0x188;
const VOICE_STATUS_SIZE: usize = 0x10;
const WAVE_BUFFER_SIZE: usize = 0x38;
const EFFECT_SIZE: usize = 0xC0;
const EFFECT_1_STATUS_SIZE: usize = 0x10;
const EFFECT_2_STATUS_SIZE: usize = 0x90;
const RESULT_STATE_SIZE: usize = 0x80;
const SPLITTER_HEADER_SIZE: usize = 0x20;
const MIX_DIRTY_HEADER_SIZE: usize = 0x20;
const MIX_SIZE: usize = 0x930;
const SINK_SIZE: usize = 0x140;
const SINK_STATUS_SIZE: usize = 0x20;
const PERFORMANCE_SIZE: usize = 0x10;
const PERFORMANCE_STATUS_SIZE: usize = 0x10;
const RENDER_INFO_SIZE: usize = 0x10;

/// The u32 fields of UpdateDataHeader (Ryujinx UpdateDataHeader.cs).
const REVISION_FIELD: usize = 0;
const BEHAVIOUR_FIELD: usize = 1;
const POOLS_FIELD: usize = 2;
const VOICES_FIELD: usize = 3;
const CHANNEL_RESOURCES_FIELD: usize = 4;
const EFFECTS_FIELD: usize = 5;
const MIXES_FIELD: usize = 6;
const SINKS_FIELD: usize = 7;
const PERFORMANCE_FIELD: usize = 8;
const SPLITTERS_FIELD: usize = 9;
const RENDER_INFO_FIELD: usize = 10;
const TOTAL_FIELD: usize = 15;
const HEADER_FIELDS: usize = HEADER_SIZE / 4;

/// "SNDH", the magic of the splitter data (Ryujinx
/// SplitterInParameterHeader.cs).
const SPLITTER_MAGIC: u32 = u32::from_le_bytes(*b"SNDH");

/// The size of the frame header of the performance data (Ryujinx
/// PerformanceFrameHeaderVersion1.cs and PerformanceFrameHeaderVersion2.cs).
const PERFORMANCE_1_HEADER_SIZE: usize = 0x18;
const PERFORMANCE_2_HEADER_SIZE: usize = 0x30;

const WAVE_BUFFER_COUNT: usize = 4;
const CHANNEL_COUNT_MAX: usize = 6;
const ERROR_COUNT_MAX: usize = 10;

/// The memory pool states (Ryujinx MemoryPoolUserState.cs).
const POOL_REQUEST_DETACH: u32 = 2;
const POOL_DETACHED: u32 = 3;
const POOL_REQUEST_ATTACH: u32 = 4;
const POOL_ATTACHED: u32 = 5;

/// Memory pools are pages of 4 KiB (Ryujinx PoolMapper.cs, Update).
const POOL_ALIGNMENT: u64 = 0x1000;

/// The sample formats of voices (Ryujinx SampleFormat.cs).
const FORMAT_PCM_INT16: u8 = 2;
const FORMAT_PCM_FLOAT: u8 = 5;
const FORMAT_ADPCM: u8 = 6;

/// The flags of DecodingBehaviour (Ryujinx VoiceInParameter1.cs).
const PLAYED_SAMPLE_COUNT_RESET_AT_LOOP: u16 = 1;
const SKIP_PITCH_AND_SAMPLE_RATE_CONVERSION: u16 = 2;

/// The high sample rate conversion quality, which keeps 8 samples of
/// history instead of 4 (Ryujinx DataSourceHelper.cs,
/// GetPitchLimitBySrcQuality).
const SRC_QUALITY_HIGH: u8 = 1;

/// The samples of the decode buffer of the DSP: a frame that needs more
/// does not play (Ryujinx DataSourceHelper.cs, ProcessWaveBuffers).
const DECODE_BUFFER_SAMPLES: i64 = 0x3F00;

/// The fraction bits of the position of a voice.
const FRACTION_BITS: u32 = 15;

/// The effect types (Ryujinx EffectType.cs).
const EFFECT_INVALID: u8 = 0;
const EFFECT_BUFFER_MIX: u8 = 1;
const EFFECT_AUX: u8 = 2;
const EFFECT_DELAY: u8 = 3;
const EFFECT_REVERB: u8 = 4;
const EFFECT_REVERB_3D: u8 = 5;
const EFFECT_BIQUAD_FILTER: u8 = 6;
const EFFECT_LIMITER: u8 = 7;
const EFFECT_CAPTURE: u8 = 8;
const EFFECT_COMPRESSOR: u8 = 9;

/// The effect states of the status (Ryujinx EffectState.cs).
const EFFECT_ENABLED: u8 = 3;
const EFFECT_DISABLED: u8 = 4;

/// The size of the two AuxiliaryBufferInfo of an aux buffer (Ryujinx
/// AuxiliaryBufferHeader.cs).
const AUX_HEADER_SIZE: u64 = 0x80;

/// The sink types (Ryujinx SinkType.cs).
const SINK_INVALID: u8 = 0;
const SINK_DEVICE: u8 = 1;
const SINK_CIRCULAR_BUFFER: u8 = 2;

/// The bytes of a sample in a circular buffer sink (Ryujinx Constants.cs,
/// TargetSampleSize).
const CIRCULAR_BUFFER_SAMPLE_SIZE: u32 = 2;

/// The mix IDs (Ryujinx Constants.cs).
const FINAL_MIX_ID: i32 = 0;
const UNUSED_MIX_ID: i32 = i32::MAX;

/// Smac's bound on the objects of a renderer. The renderer of the console
/// keeps its objects in the work buffer of the program, so the size of
/// the work buffer bounds them. Smac keeps them in its own memory, so it
/// bounds them here instead, far above the counts that programs ask for.
const OBJECT_LIMIT: u64 = 1 << 18;

/// An error of the renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RendererError {
    /// The renderer of the console refuses the input with this audio
    /// result code.
    Result(u32),
    /// The input has a value that no source documents.
    Unsupported(String),
}

impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RendererError::Result(code) => write!(f, "audio renderer result {code:#x}"),
            RendererError::Unsupported(what) => write!(f, "unsupported audio renderer {what}"),
        }
    }
}

const INVALID: RendererError = RendererError::Result(RESULT_INVALID_UPDATE_INFO);

/// The number of a revision: the bytes "RE", 'V' (or 'v' for Switch 2
/// programs, Lichii feature_support.h), and '0' plus the number. Gives
/// `None` for other values and for numbers above `NEWEST_REVISION`.
pub fn revision_number(revision: u32) -> Option<u32> {
    let [r, e, v, number] = revision.to_le_bytes();
    let number = u32::from(number).checked_sub(u32::from(b'0'))?;
    (r == b'R' && e == b'E' && (v == b'V' || v == b'v') && number <= NEWEST_REVISION)
        .then_some(number)
}

/// The AudioRendererParameterInternal of a renderer (Ryujinx
/// AudioRendererConfiguration.cs; Eden audio_renderer_parameter.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RendererConfig {
    pub sample_rate: u32,
    pub sample_count: u32,
    pub mix_buffer_count: u32,
    pub sub_mix_count: u32,
    pub voice_count: u32,
    pub sink_count: u32,
    pub effect_count: u32,
    pub performance_frame_count: u32,
    pub splitter_count: u32,
    pub splitter_destination_count: u32,
    pub revision: u32,
}

impl RendererConfig {
    /// The size of AudioRendererParameterInternal.
    pub const SIZE: usize = 0x34;

    /// Reads the parameter. Gives `None` for fewer than `SIZE` bytes.
    pub fn parse(bytes: &[u8]) -> Option<RendererConfig> {
        let bytes = bytes.get(..Self::SIZE)?;
        Some(RendererConfig {
            sample_rate: u32_at(bytes, 0x00),
            sample_count: u32_at(bytes, 0x04),
            mix_buffer_count: u32_at(bytes, 0x08),
            sub_mix_count: u32_at(bytes, 0x0C),
            voice_count: u32_at(bytes, 0x10),
            sink_count: u32_at(bytes, 0x14),
            effect_count: u32_at(bytes, 0x18),
            performance_frame_count: u32_at(bytes, 0x1C),
            splitter_count: u32_at(bytes, 0x24),
            splitter_destination_count: u32_at(bytes, 0x28),
            revision: u32_at(bytes, 0x30),
        })
    }

    /// The memory pools: one for each effect and four for each voice
    /// (Ryujinx AudioRenderSystem.cs, Initialize).
    fn pool_count(&self) -> u64 {
        u64::from(self.effect_count) + u64::from(self.voice_count) * WAVE_BUFFER_COUNT as u64
    }

    fn mix_count(&self) -> u64 {
        u64::from(self.sub_mix_count) + 1
    }

    /// The objects that Smac keeps for the renderer.
    fn object_count(&self) -> u64 {
        let mixes = self
            .mix_count()
            .saturating_mul(1 + u64::from(self.effect_count));
        (2 * u64::from(self.voice_count))
            .saturating_add(self.pool_count())
            .saturating_add(u64::from(self.effect_count))
            .saturating_add(mixes)
            .saturating_add(u64::from(self.sink_count))
    }
}

/// The state of a memory pool (Ryujinx MemoryPoolInfo.cs). The DSP of
/// Smac maps a pool at its CPU address (Ryujinx
/// AudioProcessorMemoryManager.cs, Map).
#[derive(Clone, Copy, Default)]
struct MemoryPool {
    address: u64,
    size: u64,
    mapped: bool,
    /// A command of the last frame reads the pool.
    used: bool,
}

impl MemoryPool {
    fn contains(&self, address: u64, size: u64) -> bool {
        self.address <= address
            && u128::from(address) + u128::from(size)
                <= u128::from(self.address) + u128::from(self.size)
    }

    /// PoolMapper.Update: RequestAttach attaches the pool, RequestDetach
    /// detaches it unless a command of the last frame reads it. Other
    /// states change nothing and give no status.
    fn update(&mut self, parameter: &[u8], status: &mut [u8]) -> Result<(), RendererError> {
        let state = u32_at(parameter, 0x10);
        if state != POOL_REQUEST_ATTACH && state != POOL_REQUEST_DETACH {
            return Ok(());
        }
        let address = u64_at(parameter, 0x00);
        let size = u64_at(parameter, 0x08);
        if address == 0
            || !address.is_multiple_of(POOL_ALIGNMENT)
            || size == 0
            || !size.is_multiple_of(POOL_ALIGNMENT)
        {
            return Err(INVALID);
        }
        let new_state = if state == POOL_REQUEST_ATTACH {
            self.address = address;
            self.size = size;
            self.mapped = true;
            POOL_ATTACHED
        } else {
            if self.address != address || self.size != size {
                return Err(INVALID);
            }
            if self.used {
                return Ok(());
            }
            self.address = 0;
            self.size = 0;
            self.mapped = false;
            POOL_DETACHED
        };
        put(status, 0, &new_state.to_le_bytes());
        Ok(())
    }
}

/// A range of guest memory that a command reads (Ryujinx AddressInfo.cs).
#[derive(Clone, Copy, Default)]
struct AddressInfo {
    address: u64,
    size: u64,
    /// The memory pool that held the range when the program gave it.
    pool: Option<usize>,
    /// The DSP address of a range in no pool, with force mapping, or 0.
    force_mapped: u64,
}

impl AddressInfo {
    const EMPTY: AddressInfo = AddressInfo {
        address: 0,
        size: 0,
        pool: None,
        force_mapped: 0,
    };

    /// GetReference: whether the DSP reaches the range. With `mark_used`,
    /// the pool of the range is in use in this frame.
    fn reach(&self, pools: &mut [MemoryPool], mark_used: bool) -> bool {
        match self.pool.and_then(|index| pools.get_mut(index)) {
            Some(pool) if pool.mapped => {
                pool.used |= mark_used;
                pool.contains(self.address, self.size)
            }
            _ => self.force_mapped != 0,
        }
    }
}

/// The result of PoolMapper.TryAttachBuffer.
struct Attach {
    /// The DSP reaches the range.
    mapped: bool,
    /// The range is in no memory pool: the update gives an
    /// InvalidAddressInfo error with the address.
    error: bool,
}

/// PoolMapper: finds the memory pools of ranges.
struct Mapper<'a> {
    pools: &'a [MemoryPool],
    /// The behaviour flag that maps ranges outside the pools.
    force: bool,
}

impl Mapper<'_> {
    fn attach(&self, info: &mut AddressInfo, address: u64, size: u64) -> Attach {
        *info = AddressInfo {
            address,
            size,
            ..AddressInfo::EMPTY
        };
        if address != 0 {
            if let Some(index) = self.pools.iter().position(|p| p.contains(address, size)) {
                info.pool = Some(index);
                return Attach {
                    mapped: true,
                    error: false,
                };
            }
            if self.force {
                info.force_mapped = address;
            }
        }
        Attach {
            mapped: self.force,
            error: true,
        }
    }
}

/// An entry of the error status (Ryujinx BehaviourParameter.cs, ErrorInfo).
#[derive(Clone, Copy, Default)]
struct ErrorInfo {
    code: u32,
    extra: u64,
}

/// The errors of an update, at most 10 (Ryujinx BehaviourInfo.cs). A new
/// update clears the count, not the entries: the status gives all 10.
#[derive(Default)]
struct ErrorList {
    entries: [ErrorInfo; ERROR_COUNT_MAX],
    count: usize,
}

impl ErrorList {
    fn push(&mut self, code: u32, extra: u64) {
        if let Some(entry) = self.entries.get_mut(self.count) {
            *entry = ErrorInfo { code, extra };
            self.count += 1;
        }
    }

    fn push_address_error(&mut self, attach: &Attach, address: u64) {
        if attach.error {
            self.push(RESULT_INVALID_ADDRESS_INFO, address);
        }
    }
}

/// The play state of a voice on the server (Ryujinx
/// Server/Types/PlayState.cs).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayState {
    Started,
    Stopped,
    Stopping,
    Paused,
}

/// A wave buffer of a voice (Ryujinx Server/Voice/WaveBuffer.cs).
#[derive(Clone, Copy)]
struct WaveBuffer {
    buffer: AddressInfo,
    context: AddressInfo,
    start: u32,
    end: u32,
    looping: bool,
    end_of_stream: bool,
    /// The DSP has the buffer (IsSendToAudioProcessor).
    sent_to_dsp: bool,
    loop_start: u32,
    loop_end: u32,
    loop_count: i32,
}

impl WaveBuffer {
    const INITIAL: WaveBuffer = WaveBuffer {
        buffer: AddressInfo::EMPTY,
        context: AddressInfo::EMPTY,
        start: 0,
        end: 0,
        looping: false,
        end_of_stream: false,
        sent_to_dsp: true,
        loop_start: 0,
        loop_end: 0,
        loop_count: 0,
    };
}

/// The playback state of a channel of a voice (Ryujinx
/// Common/VoiceState.cs).
#[derive(Clone, Copy, Default)]
struct VoiceState {
    played_sample_count: u64,
    offset: u32,
    wave_buffer_index: u32,
    valid: [bool; WAVE_BUFFER_COUNT],
    consumed: u32,
    /// The position between two samples, in 1 / 2^15 samples.
    fraction: u32,
    loop_count: i32,
}

impl VoiceState {
    /// MarkEndOfBufferWaveBufferProcessing.
    fn end_wave_buffer(&mut self, wave_buffer: &WaveBuffer, index: &mut usize, played: &mut u64) {
        if let Some(valid) = self.valid.get_mut(*index) {
            *valid = false;
        }
        *index = (*index + 1) % WAVE_BUFFER_COUNT;
        self.loop_count = 0;
        self.consumed = self.consumed.wrapping_add(1);
        if wave_buffer.end_of_stream {
            *played = 0;
        }
    }

    /// Plays `sample_count` samples of the renderer rate from the wave
    /// buffers of `voice` (Ryujinx DataSourceHelper.cs,
    /// ProcessWaveBuffers), without decoding them.
    fn play(&mut self, voice: &Voice, target_rate: u32, sample_count: u32, wave_buffer_2: bool) {
        let ratio = voice.sample_rate as f32 / target_rate as f32 * voice.pitch;
        // A float to integer cast saturates, and gives 0 for NaN.
        let ratio = (ratio * (1 << FRACTION_BITS) as f32) as i64;
        let Some(total) = ratio
            .checked_mul(i64::from(sample_count))
            .and_then(|total| total.checked_add(i64::from(self.fraction)))
        else {
            return;
        };
        let needed = total >> FRACTION_BITS;
        let history = if voice.src_quality == SRC_QUALITY_HIGH {
            8
        } else {
            4
        };
        if total < 0 || needed + history > DECODE_BUFFER_SAMPLES {
            return;
        }

        let mut index = self.wave_buffer_index as usize % WAVE_BUFFER_COUNT;
        let mut played = self.played_sample_count;
        let mut offset = i64::from(self.offset);
        let mut decoded_total = 0;
        while decoded_total < needed {
            if !self.valid[index] {
                break;
            }
            let wave_buffer = &voice.wave_buffers[index];
            // Wave buffers of version 1 have no loop points and loop
            // forever (Ryujinx Server/Voice/WaveBuffer.cs, ToCommon).
            let (loop_count, loop_start, loop_end) = if wave_buffer_2 {
                (
                    wave_buffer.loop_count,
                    wave_buffer.loop_start,
                    wave_buffer.loop_end,
                )
            } else {
                (-1, 0, 0)
            };
            let (start, end) = if self.loop_count > 0
                && loop_start != 0
                && loop_end != 0
                && loop_start <= loop_end
            {
                (loop_start, loop_end)
            } else {
                (wave_buffer.start, wave_buffer.end)
            };
            let length = i64::from(end) - i64::from(start);
            let decoded = if voice.readable[index] && end >= start {
                (needed - decoded_total).min(length - offset).max(0)
            } else {
                0
            };
            decoded_total += decoded;
            offset += decoded;
            played = played.wrapping_add(decoded as u64);
            if offset >= length || decoded == 0 {
                offset = 0;
                if wave_buffer.looping {
                    self.loop_count = self.loop_count.wrapping_add(1);
                    if loop_count >= 0 && (decoded == 0 || self.loop_count > loop_count) {
                        self.end_wave_buffer(wave_buffer, &mut index, &mut played);
                    }
                    if decoded == 0 {
                        break;
                    }
                    if voice.decoding_behaviour & PLAYED_SAMPLE_COUNT_RESET_AT_LOOP != 0 {
                        played = 0;
                    }
                } else {
                    self.end_wave_buffer(wave_buffer, &mut index, &mut played);
                }
            }
        }

        self.wave_buffer_index = index as u32;
        self.played_sample_count = played;
        self.offset = offset as u32;
        if voice.decoding_behaviour & SKIP_PITCH_AND_SAMPLE_RATE_CONVERSION == 0 {
            self.fraction = (total & ((1 << FRACTION_BITS) - 1)) as u32;
        }
    }
}

/// A voice (Ryujinx Server/Voice/VoiceInfo.cs): the fields that the
/// playback and the status depend on.
#[derive(Clone, Copy)]
struct Voice {
    in_use: bool,
    is_new: bool,
    was_playing: bool,
    sample_format: u8,
    sample_rate: u32,
    channel_count: usize,
    pitch: f32,
    play_state: PlayState,
    previous_play_state: PlayState,
    src_quality: u8,
    decoding_behaviour: u16,
    flush_count: u8,
    wave_buffer_count: u32,
    wave_buffer_index: u32,
    channel_resource_ids: [usize; CHANNEL_COUNT_MAX],
    data_source_state: AddressInfo,
    data_source_state_unmapped: bool,
    buffer_info_unmapped: bool,
    wave_buffers: [WaveBuffer; WAVE_BUFFER_COUNT],
    /// The DSP plays the voice in this frame.
    plays: bool,
    /// The DSP reaches the samples of each wave buffer in this frame.
    readable: [bool; WAVE_BUFFER_COUNT],
}

impl Voice {
    /// A voice after VoiceInfo.Initialize. The previous play state of a
    /// voice that was never updated is Started (the zero value).
    const INITIAL: Voice = Voice {
        in_use: false,
        is_new: false,
        was_playing: false,
        sample_format: 0,
        sample_rate: 0,
        channel_count: 0,
        pitch: 0.0,
        play_state: PlayState::Stopped,
        previous_play_state: PlayState::Started,
        src_quality: 0,
        decoding_behaviour: 0,
        flush_count: 0,
        wave_buffer_count: 0,
        wave_buffer_index: 0,
        channel_resource_ids: [0; CHANNEL_COUNT_MAX],
        data_source_state: AddressInfo::EMPTY,
        data_source_state_unmapped: false,
        buffer_info_unmapped: false,
        wave_buffers: [WaveBuffer::INITIAL; WAVE_BUFFER_COUNT],
        plays: false,
        readable: [false; WAVE_BUFFER_COUNT],
    };

    /// VoiceInfo.Initialize, which keeps the previous play state.
    fn initialize(&mut self) {
        *self = Voice {
            previous_play_state: self.previous_play_state,
            ..Voice::INITIAL
        };
    }

    /// The channel resources of the voice: the indexes of its states.
    fn channels(&self) -> &[usize] {
        &self.channel_resource_ids[..self.channel_count.min(CHANNEL_COUNT_MAX)]
    }

    /// ShouldSkip. Smac drops no voices.
    fn should_skip(&self) -> bool {
        !self.in_use
            || self.wave_buffer_count == 0
            || self.data_source_state_unmapped
            || self.buffer_info_unmapped
    }

    /// UpdatePlayState, from the PlayState of the program (Ryujinx
    /// Common/PlayState.cs).
    fn update_play_state(&mut self, state: u8) -> Result<(), RendererError> {
        let old = self.play_state;
        self.previous_play_state = old;
        self.play_state = match state {
            0 => PlayState::Started,
            1 if old == PlayState::Stopped => return Ok(()),
            1 => PlayState::Stopping,
            2 => PlayState::Paused,
            _ => {
                return Err(RendererError::Unsupported(format!(
                    "voice play state {state}"
                )));
            }
        };
        Ok(())
    }

    /// The command generation of a frame (UpdateForCommandGeneration and
    /// GenerateDataSource) on the DSP states. Gives whether the DSP plays
    /// the voice.
    fn generate(&mut self, states: &mut [VoiceState], pools: &mut [MemoryPool]) -> bool {
        let ids = self.channel_resource_ids;
        let ids = &ids[..self.channel_count.min(CHANNEL_COUNT_MAX)];
        if self.is_new {
            for &id in ids {
                if let Some(state) = states.get_mut(id) {
                    *state = VoiceState::default();
                }
            }
            self.is_new = false;
        }
        if self.flush_count != 0 {
            self.flush(states, ids);
            self.flush_count = 0;
        }
        match self.play_state {
            PlayState::Started => {
                for (index, wave_buffer) in self.wave_buffers.iter_mut().enumerate() {
                    if !wave_buffer.sent_to_dsp {
                        for &id in ids {
                            if let Some(state) = states.get_mut(id) {
                                state.valid[index] = true;
                            }
                        }
                        wave_buffer.sent_to_dsp = true;
                    }
                }
                self.was_playing = false;
                let plays = ids
                    .first()
                    .and_then(|&id| states.get(id))
                    .is_some_and(|state| state.valid.contains(&true));
                if plays {
                    // The data source commands read the wave buffers.
                    for (wave_buffer, readable) in self.wave_buffers.iter().zip(&mut self.readable)
                    {
                        let reached = wave_buffer.buffer.reach(pools, true);
                        *readable = reached && wave_buffer.buffer.size as u32 != 0;
                        if wave_buffer.context.address != 0 {
                            wave_buffer.context.reach(pools, true);
                        }
                    }
                    if self.sample_format == FORMAT_ADPCM {
                        self.data_source_state.reach(pools, true);
                    }
                }
                plays
            }
            PlayState::Stopping => {
                for (index, wave_buffer) in self.wave_buffers.iter_mut().enumerate() {
                    wave_buffer.sent_to_dsp = true;
                    for &id in ids {
                        if let Some(state) = states.get_mut(id) {
                            if state.valid[index] {
                                state.wave_buffer_index =
                                    (state.wave_buffer_index + 1) % WAVE_BUFFER_COUNT as u32;
                                state.consumed = state.consumed.wrapping_add(1);
                            }
                            state.valid[index] = false;
                        }
                    }
                }
                for &id in ids {
                    if let Some(state) = states.get_mut(id) {
                        state.offset = 0;
                        state.played_sample_count = 0;
                        state.fraction = 0;
                    }
                }
                self.play_state = PlayState::Stopped;
                self.was_playing = self.previous_play_state == PlayState::Started;
                false
            }
            PlayState::Stopped | PlayState::Paused => {
                for wave_buffer in &self.wave_buffers {
                    wave_buffer.buffer.reach(pools, true);
                    wave_buffer.context.reach(pools, true);
                }
                if self.sample_format == FORMAT_ADPCM && self.data_source_state.address != 0 {
                    self.data_source_state.reach(pools, true);
                }
                self.was_playing = self.previous_play_state == PlayState::Started;
                false
            }
        }
    }

    /// FlushWaveBuffers: the next `flush_count` wave buffers are consumed.
    fn flush(&mut self, states: &mut [VoiceState], ids: &[usize]) {
        let mut index = self.wave_buffer_index as usize % WAVE_BUFFER_COUNT;
        for _ in 0..self.flush_count {
            self.wave_buffers[index].sent_to_dsp = true;
            for &id in ids {
                if let Some(state) = states.get_mut(id)
                    && state.valid[index]
                {
                    state.wave_buffer_index =
                        (state.wave_buffer_index + 1) % WAVE_BUFFER_COUNT as u32;
                    state.consumed = state.consumed.wrapping_add(1);
                    state.valid[index] = false;
                }
            }
            index = (index + 1) % WAVE_BUFFER_COUNT;
        }
    }
}

/// Whether the sample offsets of a wave buffer fit in its size (Ryujinx
/// WaveBufferInternal.IsSampleOffsetValid).
fn offsets_fit(format: u8, start: u32, end: u32, size: u64) -> Result<bool, RendererError> {
    let fits = |bytes: fn(u64) -> u64| bytes(start.into()) <= size && bytes(end.into()) <= size;
    match format {
        FORMAT_PCM_INT16 => Ok(fits(|samples| samples * 2)),
        FORMAT_PCM_FLOAT => Ok(fits(|samples| samples * 4)),
        FORMAT_ADPCM => Ok(fits(adpcm_size)),
        _ => Err(RendererError::Unsupported(format!(
            "voice sample format {format}"
        ))),
    }
}

/// The bytes of `samples` ADPCM samples: frames of 8 bytes and 14 samples
/// (Ryujinx AdpcmHelper.cs, GetAdpcmDataSize).
fn adpcm_size(samples: u64) -> u64 {
    let rest = samples % 14;
    let extra = if rest == 0 {
        0
    } else {
        rest / 2 + 1 + rest % 2
    };
    samples / 14 * 8 + extra
}

/// The usage state of an effect (Ryujinx UsageState.cs).
#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageState {
    Invalid,
    New,
    Enabled,
    Disabled,
}

/// An effect (Ryujinx Server/Effect): the fields that its status and the
/// memory pools depend on.
#[derive(Clone, Copy)]
struct Effect {
    kind: u8,
    enabled: bool,
    buffer_unmapped: bool,
    usage: UsageState,
    mix_id: i32,
    processing_order: u32,
    work_buffers: [AddressInfo; 2],
}

impl Effect {
    /// A new effect of a type (StateUpdater.ResetEffect).
    fn new(kind: u8) -> Result<Effect, RendererError> {
        if kind > EFFECT_COMPRESSOR {
            return Err(RendererError::Unsupported(format!("effect type {kind}")));
        }
        Ok(Effect {
            kind,
            enabled: false,
            buffer_unmapped: false,
            usage: UsageState::Invalid,
            mix_id: UNUSED_MIX_ID,
            processing_order: u32::MAX,
            work_buffers: [AddressInfo::EMPTY; 2],
        })
    }

    /// UpdateParameterBase.
    fn update_base(&mut self, parameter: &[u8]) {
        self.mix_id = i32_at(parameter, 0x04);
        self.processing_order = u32_at(parameter, 0x18);
    }

    /// The Update of each effect type, from EffectInParameterVersion1 or
    /// EffectInParameterVersion2 (the same layout).
    fn update(&mut self, parameter: &[u8], mapper: &Mapper<'_>, errors: &mut ErrorList) {
        let is_new = u8_at(parameter, 0x01) != 0;
        let enabled = u8_at(parameter, 0x02) != 0;
        let remap = self.buffer_unmapped || is_new;
        // The parameters of each type start at 0x20.
        match self.kind {
            EFFECT_BUFFER_MIX | EFFECT_BIQUAD_FILTER | EFFECT_COMPRESSOR => {
                self.update_base(parameter);
                self.enabled = enabled;
            }
            EFFECT_AUX => {
                self.update_base(parameter);
                self.enabled = enabled;
                if remap {
                    let size = 4 * u64::from(u32_at(parameter, 0x58)) + AUX_HEADER_SIZE;
                    let send_address = u64_at(parameter, 0x60);
                    let return_address = u64_at(parameter, 0x70);
                    let send = mapper.attach(&mut self.work_buffers[0], send_address, size);
                    let back = mapper.attach(&mut self.work_buffers[1], return_address, size);
                    self.buffer_unmapped = !send.mapped && !back.mapped;
                    errors.push_address_error(&back, return_address);
                }
            }
            EFFECT_CAPTURE => {
                self.update_base(parameter);
                self.enabled = enabled;
                if remap {
                    let size = 4 * u64::from(u32_at(parameter, 0x58)) + AUX_HEADER_SIZE;
                    let send_address = u64_at(parameter, 0x60);
                    let send = mapper.attach(&mut self.work_buffers[0], send_address, size);
                    self.buffer_unmapped = !send.mapped;
                    errors.push_address_error(&send, send_address);
                }
            }
            EFFECT_DELAY | EFFECT_REVERB | EFFECT_REVERB_3D => {
                if !channel_count_valid(u16_at(parameter, 0x2C)) {
                    return;
                }
                self.update_base(parameter);
                if !channel_count_valid(u16_at(parameter, 0x2E)) {
                    return;
                }
                self.enabled = enabled;
                if remap {
                    self.attach_work_buffer(parameter, mapper, errors);
                }
            }
            EFFECT_LIMITER => {
                self.update_base(parameter);
                self.enabled = enabled;
                if remap {
                    self.attach_work_buffer(parameter, mapper, errors);
                }
            }
            _ => {}
        }
    }

    /// Attaches the work buffer (BufferBase and BufferSize) of a new effect.
    fn attach_work_buffer(
        &mut self,
        parameter: &[u8],
        mapper: &Mapper<'_>,
        errors: &mut ErrorList,
    ) {
        self.usage = UsageState::New;
        let address = u64_at(parameter, 0x08);
        let size = u64_at(parameter, 0x10);
        let attach = mapper.attach(&mut self.work_buffers[0], address, size);
        self.buffer_unmapped = !attach.mapped;
        errors.push_address_error(&attach, address);
    }

    /// StoreStatus: the state of the effect status.
    fn status(&self, renderer_active: bool) -> u8 {
        let enabled = if renderer_active {
            self.usage != UsageState::Disabled
        } else {
            self.usage == UsageState::New
        };
        if enabled {
            EFFECT_ENABLED
        } else {
            EFFECT_DISABLED
        }
    }

    /// InitializeResultState: the statistics of a new limiter or
    /// compressor (Ryujinx LimiterStatistics.cs and
    /// CompressorStatistics.cs, Reset).
    fn initialize_result(&self, parameter: &[u8], result: &mut [u8; RESULT_STATE_SIZE]) {
        match self.kind {
            EFFECT_LIMITER => {
                // InputMax: 6 zeros; CompressionGainMin: 6 ones.
                result[..0x18].fill(0);
                for channel in 0..CHANNEL_COUNT_MAX {
                    put(result, 0x18 + 4 * channel, &1.0_f32.to_le_bytes());
                }
            }
            EFFECT_COMPRESSOR => {
                // MaximumMean 0, MinimumGain 1, and the LastSamples of the
                // channels 0.
                put(result, 0x00, &0.0_f32.to_le_bytes());
                put(result, 0x04, &1.0_f32.to_le_bytes());
                let channels = usize::from(u16_at(parameter, 0x2E)).min(CHANNEL_COUNT_MAX);
                result[0x08..0x08 + 4 * channels].fill(0);
            }
            _ => {}
        }
    }

    /// The command generation of the effect in a frame: its commands read
    /// its work buffers (GetWorkBuffer), and UpdateForCommandGeneration
    /// sets its usage state.
    fn generate(&mut self, pools: &mut [MemoryPool]) {
        if self.enabled {
            let buffers = match self.kind {
                EFFECT_AUX => &self.work_buffers[..],
                EFFECT_CAPTURE | EFFECT_DELAY | EFFECT_REVERB | EFFECT_REVERB_3D
                | EFFECT_LIMITER => &self.work_buffers[..1],
                _ => &[],
            };
            for buffer in buffers {
                buffer.reach(pools, true);
            }
        }
        self.usage = if self.enabled {
            UsageState::Enabled
        } else {
            UsageState::Disabled
        };
    }
}

/// The channel counts of effects (Ryujinx EffectInParameterVersion1.cs,
/// IsChannelCountValid).
fn channel_count_valid(count: u16) -> bool {
    matches!(count, 1 | 2 | 4 | 6)
}

/// A mix (Ryujinx Server/Mix/MixInfo.cs): the fields that the command
/// generation of the effects depends on.
#[derive(Clone, Copy)]
struct Mix {
    used: bool,
    mix_id: i32,
}

/// A sink (Ryujinx Server/Sink): the fields that its status depends on.
#[derive(Clone, Copy)]
struct Sink {
    kind: u8,
    used: bool,
    should_skip: bool,
    buffer: AddressInfo,
    buffer_size: u32,
    input_count: u32,
    sample_count: u32,
    last_written: u32,
    old_written: u32,
    current_write: u32,
}

impl Sink {
    /// A new sink of a type (StateUpdater.ResetSink).
    fn new(kind: u8) -> Result<Sink, RendererError> {
        if kind > SINK_CIRCULAR_BUFFER {
            return Err(RendererError::Unsupported(format!("sink type {kind}")));
        }
        Ok(Sink {
            kind,
            used: false,
            should_skip: false,
            buffer: AddressInfo::EMPTY,
            buffer_size: 0,
            input_count: 0,
            sample_count: 0,
            last_written: 0,
            old_written: 0,
            current_write: 0,
        })
    }

    /// The Update of each sink type, from SinkInParameter. The parameters
    /// of each type start at 0x20.
    fn update(
        &mut self,
        parameter: &[u8],
        status: &mut [u8],
        mapper: &Mapper<'_>,
        errors: &mut ErrorList,
    ) {
        let used = u8_at(parameter, 0x01) != 0;
        match self.kind {
            SINK_DEVICE => self.used = used,
            SINK_CIRCULAR_BUFFER => {
                if used != self.used || self.should_skip {
                    self.used = used;
                    let address = u64_at(parameter, 0x20);
                    let size = u32_at(parameter, 0x28);
                    if used {
                        let attach = mapper.attach(&mut self.buffer, address, size.into());
                        self.should_skip = !attach.mapped;
                        errors.push_address_error(&attach, address);
                    }
                    self.buffer_size = size;
                    self.input_count = u32_at(parameter, 0x2C);
                    self.sample_count = u32_at(parameter, 0x30);
                }
                put(status, 0, &self.last_written.to_le_bytes());
            }
            _ => {}
        }
    }

    /// The command generation of the sink in a frame: a circular buffer
    /// sink writes a frame of samples (CircularBufferSink.cs,
    /// UpdateForCommandGeneration).
    fn generate(&mut self, pools: &mut [MemoryPool]) {
        if !self.used || self.should_skip || self.kind != SINK_CIRCULAR_BUFFER {
            return;
        }
        self.buffer.reach(pools, true);
        let frame_size = CIRCULAR_BUFFER_SAMPLE_SIZE
            .wrapping_mul(self.sample_count)
            .wrapping_mul(self.input_count);
        self.last_written = self.old_written;
        self.old_written = self.current_write;
        self.current_write = self.current_write.wrapping_add(frame_size);
        if self.buffer_size > 0 {
            self.current_write %= self.buffer_size;
        }
    }
}

/// The UpdateDataHeader of the input.
struct InHeader([u32; HEADER_FIELDS]);

impl InHeader {
    fn field(&self, field: usize) -> u32 {
        self.0[field]
    }

    /// Checks that a section has `count` items of `size` bytes.
    fn check(&self, field: usize, count: usize, size: usize) -> Result<u64, RendererError> {
        let expected = u64::from(self.field(field));
        ((count as u64).checked_mul(size as u64) == Some(expected))
            .then_some(expected)
            .ok_or(INVALID)
    }
}

/// The input of an update, read in order.
struct Input<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Input<'a> {
    fn take(&mut self, size: u64) -> Result<&'a [u8], RendererError> {
        let size = usize::try_from(size).map_err(|_| INVALID)?;
        let end = self.position.checked_add(size).ok_or(INVALID)?;
        let bytes = self.bytes.get(self.position..end).ok_or(INVALID)?;
        self.position = end;
        Ok(bytes)
    }
}

/// The output of an update, written in order after its header.
struct Output<'a> {
    bytes: &'a mut [u8],
    position: usize,
    header: [u32; HEADER_FIELDS],
}

impl Output<'_> {
    /// The next section, and its size in the header.
    fn section(&mut self, field: usize, size: usize) -> Result<&mut [u8], RendererError> {
        let size32 = u32::try_from(size).map_err(|_| INVALID)?;
        let end = self.position.checked_add(size).ok_or(INVALID)?;
        let bytes = self.bytes.get_mut(self.position..end).ok_or(INVALID)?;
        self.position = end;
        self.header[field] = size32;
        self.header[TOTAL_FIELD] = self.header[TOTAL_FIELD]
            .checked_add(size32)
            .ok_or(INVALID)?;
        Ok(bytes)
    }

    fn write_header(&mut self) {
        for (index, value) in self.header.iter().enumerate() {
            put(self.bytes, 4 * index, &value.to_le_bytes());
        }
    }
}

/// The state of an audio renderer.
pub struct RendererState {
    config: RendererConfig,
    /// The number of the revision of the renderer.
    revision: u32,
    active: bool,
    elapsed_frames: u64,
    /// The behaviour flags of the last update.
    flags: u64,
    errors: ErrorList,
    pools: Vec<MemoryPool>,
    voices: Vec<Voice>,
    /// The voice states of each channel resource that updates read: a copy
    /// of `dsp_states` at the command generation of the last frame.
    cpu_states: Vec<VoiceState>,
    /// The voice states of each channel resource that the DSP plays.
    dsp_states: Vec<VoiceState>,
    effects: Vec<Effect>,
    /// The result state of each effect, with effect version 2.
    effect_results: Vec<[u8; RESULT_STATE_SIZE]>,
    mixes: Vec<Mix>,
    /// The effects of each mix in processing order, `effects.len()` for
    /// each mix, with -1 after the last.
    effect_orders: Vec<i32>,
    sinks: Vec<Sink>,
}

impl RendererState {
    /// A renderer, as OpenAudioRenderer makes it. An unknown revision
    /// gives OperationFailed (Ryujinx AudioRenderSystem.cs, Initialize).
    pub fn new(config: RendererConfig) -> Result<RendererState, RendererError> {
        let revision = revision_number(config.revision)
            .ok_or(RendererError::Result(RESULT_OPERATION_FAILED))?;
        if config.object_count() > OBJECT_LIMIT {
            return Err(RendererError::Unsupported(format!(
                "renderer with {} objects (Smac allows {OBJECT_LIMIT})",
                config.object_count()
            )));
        }
        let voice_count = config.voice_count as usize;
        let effect_count = config.effect_count as usize;
        let mix_count = config.mix_count() as usize;
        let mut mixes = vec![
            Mix {
                used: false,
                mix_id: UNUSED_MIX_ID,
            };
            mix_count
        ];
        mixes[0].mix_id = FINAL_MIX_ID;
        let result_count = if revision >= EFFECT_2_REVISION {
            effect_count
        } else {
            0
        };
        Ok(RendererState {
            config,
            revision,
            active: false,
            elapsed_frames: 0,
            flags: 0,
            errors: ErrorList::default(),
            pools: vec![MemoryPool::default(); config.pool_count() as usize],
            voices: vec![Voice::INITIAL; voice_count],
            cpu_states: vec![VoiceState::default(); voice_count],
            dsp_states: vec![VoiceState::default(); voice_count],
            effects: vec![Effect::new(EFFECT_INVALID)?; effect_count],
            effect_results: vec![[0; RESULT_STATE_SIZE]; result_count],
            mixes,
            effect_orders: vec![-1; mix_count * effect_count],
            sinks: vec![Sink::new(SINK_INVALID)?; config.sink_count as usize],
        })
    }

    pub fn config(&self) -> &RendererConfig {
        &self.config
    }

    /// Start: the renderer renders frames, counted from 0.
    pub fn start(&mut self) {
        self.elapsed_frames = 0;
        self.active = true;
    }

    /// Stop: the renderer renders no frames.
    pub fn stop(&mut self) {
        self.active = false;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// RequestUpdate: reads `input`, writes the status to `output` and the
    /// performance data to `performance`.
    pub fn update(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        performance: &mut [u8],
    ) -> Result<(), RendererError> {
        output.fill(0);
        let header_bytes = input.get(..HEADER_SIZE).ok_or(INVALID)?;
        if output.len() < HEADER_SIZE {
            return Err(INVALID);
        }
        let mut fields = [0; HEADER_FIELDS];
        for (index, field) in fields.iter_mut().enumerate() {
            *field = u32_at(header_bytes, 4 * index);
        }
        let header = InHeader(fields);
        let mut input = Input {
            bytes: input,
            position: HEADER_SIZE,
        };
        let mut out_header = [0; HEADER_FIELDS];
        out_header[REVISION_FIELD] = self.config.revision;
        out_header[TOTAL_FIELD] = HEADER_SIZE as u32;
        let mut output = Output {
            bytes: output,
            position: HEADER_SIZE,
            header: out_header,
        };
        let result = self.update_sections(&header, &mut input, &mut output, performance);
        output.write_header();
        result?;
        // CheckConsumedSize.
        if input.position as u64 != u64::from(header.field(TOTAL_FIELD)) {
            return Err(INVALID);
        }
        Ok(())
    }

    fn update_sections(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
        performance: &mut [u8],
    ) -> Result<(), RendererError> {
        self.update_behaviour(header, input)?;
        self.update_pools(header, input, output)?;
        // The channel resources hold the mix volumes of the voices.
        let count = self.voices.len();
        input.take(header.check(CHANNEL_RESOURCES_FIELD, count, CHANNEL_RESOURCE_SIZE)?)?;
        self.update_voices(header, input, output)?;
        self.update_effects(header, input, output)?;
        if self.revision >= SPLITTER_REVISION {
            self.update_splitters(header, input)?;
        }
        self.update_mixes(header, input)?;
        self.update_sinks(header, input, output)?;
        self.update_performance(header, input, output, performance)?;

        let status = output.section(BEHAVIOUR_FIELD, BEHAVIOUR_STATUS_SIZE)?;
        for (index, error) in self.errors.entries.iter().enumerate() {
            put(status, 0x10 * index, &error.code.to_le_bytes());
            put(status, 0x10 * index + 8, &error.extra.to_le_bytes());
        }
        put(status, 0xA0, &(self.errors.count as u32).to_le_bytes());

        if self.revision >= ELAPSED_FRAME_COUNT_REVISION {
            let status = output.section(RENDER_INFO_FIELD, RENDER_INFO_SIZE)?;
            put(status, 0, &self.elapsed_frames.to_le_bytes());
        }
        Ok(())
    }

    /// UpdateBehaviourInfo: the revision and the flags of the update.
    fn update_behaviour(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
    ) -> Result<(), RendererError> {
        let parameter = input.take(BEHAVIOUR_SIZE as u64)?;
        if revision_number(u32_at(parameter, 0)) != Some(self.revision) {
            return Err(INVALID);
        }
        self.errors.count = 0;
        self.flags = u64_at(parameter, 8);
        if header.field(BEHAVIOUR_FIELD) != BEHAVIOUR_SIZE as u32 {
            return Err(INVALID);
        }
        Ok(())
    }

    fn update_pools(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), RendererError> {
        let count = self.pools.len();
        let parameters = input.take(header.check(POOLS_FIELD, count, POOL_SIZE)?)?;
        let statuses = output.section(POOLS_FIELD, count * POOL_STATUS_SIZE)?;
        for ((pool, parameter), status) in self
            .pools
            .iter_mut()
            .zip(parameters.as_chunks::<POOL_SIZE>().0)
            .zip(statuses.as_chunks_mut::<POOL_STATUS_SIZE>().0)
        {
            pool.update(parameter, status)?;
        }
        Ok(())
    }

    /// UpdateVoices1 and UpdateVoices2.
    fn update_voices(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), RendererError> {
        let size = if self.revision >= VOICE_2_REVISION {
            VOICE_2_SIZE
        } else {
            VOICE_1_SIZE
        };
        let count = self.voices.len();
        let parameters = input.take(header.check(VOICES_FIELD, count, size)?)?;
        let statuses = output.section(VOICES_FIELD, count * VOICE_STATUS_SIZE)?;
        for voice in &mut self.voices {
            voice.in_use = false;
        }
        let mut update = VoiceUpdate {
            revision: self.revision,
            // The fields after the two biquad filters of version 2 are 0x18
            // bytes later.
            shift: if size == VOICE_2_SIZE { 0x18 } else { 0 },
            mapper: Mapper {
                pools: &self.pools,
                force: self.flags & 1 != 0,
            },
            cpu_states: &mut self.cpu_states,
            errors: &mut self.errors,
        };
        for ((voice, parameter), status) in self
            .voices
            .iter_mut()
            .zip(parameters.chunks_exact(size))
            .zip(statuses.as_chunks_mut::<VOICE_STATUS_SIZE>().0)
        {
            update.update(voice, parameter, status)?;
        }
        Ok(())
    }

    /// UpdateEffectsVersion1 and UpdateEffectsVersion2.
    fn update_effects(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), RendererError> {
        let version_2 = self.revision >= EFFECT_2_REVISION;
        let status_size = if version_2 {
            EFFECT_2_STATUS_SIZE
        } else {
            EFFECT_1_STATUS_SIZE
        };
        let count = self.effects.len();
        let parameters = input.take(header.check(EFFECTS_FIELD, count, EFFECT_SIZE)?)?;
        let statuses = output.section(EFFECTS_FIELD, count * status_size)?;
        let mapper = Mapper {
            pools: &self.pools,
            force: self.flags & 1 != 0,
        };
        for (index, (parameter, status)) in parameters
            .as_chunks::<EFFECT_SIZE>()
            .0
            .iter()
            .zip(statuses.chunks_exact_mut(status_size))
            .enumerate()
        {
            let effect = &mut self.effects[index];
            let kind = u8_at(parameter, 0x00);
            if effect.kind != kind {
                *effect = Effect::new(kind)?;
            }
            effect.update(parameter, &mapper, &mut self.errors);
            status[0] = effect.status(self.active);
            if let Some(result) = self.effect_results.get_mut(index) {
                if u8_at(parameter, 0x01) != 0 {
                    effect.initialize_result(parameter, result);
                }
                // UpdateResultState: the limiter and the compressor give
                // their statistics.
                if effect.kind == EFFECT_LIMITER || effect.kind == EFFECT_COMPRESSOR {
                    put(status, 0x10, &result[..]);
                }
            }
        }
        Ok(())
    }

    /// UpdateSplitter. The splitters only route the sound: Smac checks the
    /// magic and skips them.
    fn update_splitters(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
    ) -> Result<(), RendererError> {
        let start = input.position;
        if self.config.splitter_count > 0 && self.config.splitter_destination_count > 0 {
            let splitter_header = input.take(SPLITTER_HEADER_SIZE as u64)?;
            if u32_at(splitter_header, 0) != SPLITTER_MAGIC {
                return Err(INVALID);
            }
        }
        input.position = start;
        input.take(header.field(SPLITTERS_FIELD).into())?;
        Ok(())
    }

    /// UpdateMixes: all the mixes (version 1), or the mixes that changed
    /// (version 2, with MixInParameterDirtyOnlyUpdate).
    fn update_mixes(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
    ) -> Result<(), RendererError> {
        let dirty_only = self.revision >= DIRTY_MIX_REVISION;
        let (count, header_size) = if dirty_only {
            let dirty = input.take(MIX_DIRTY_HEADER_SIZE as u64)?;
            (u64::from(u32_at(dirty, 4)), MIX_DIRTY_HEADER_SIZE as u64)
        } else {
            (self.mixes.len() as u64, 0)
        };
        let mixes_size = count.checked_mul(MIX_SIZE as u64).ok_or(INVALID)?;
        if mixes_size + header_size != u64::from(header.field(MIXES_FIELD)) {
            return Err(INVALID);
        }
        let parameters = input.take(mixes_size)?;

        // CheckMixParametersValidity.
        let mut buffer_count = 0;
        for parameter in parameters.as_chunks::<MIX_SIZE>().0 {
            if u8_at(parameter, 0x0C) != 0 {
                let destination = i32_at(parameter, 0x924);
                if destination != UNUSED_MIX_ID
                    && i64::from(destination) > self.mixes.len() as i64
                    && i32_at(parameter, 0x10) != FINAL_MIX_ID
                {
                    return Err(INVALID);
                }
                buffer_count += u64::from(u32_at(parameter, 0x08));
            }
        }
        if buffer_count > u64::from(self.config.mix_buffer_count) {
            return Err(INVALID);
        }

        let effect_count = self.effects.len();
        for (position, parameter) in parameters.as_chunks::<MIX_SIZE>().0.iter().enumerate() {
            let index = if dirty_only {
                usize::try_from(i32_at(parameter, 0x10)).map_err(|_| INVALID)?
            } else {
                position
            };
            let mix = self.mixes.get_mut(index).ok_or(INVALID)?;
            let orders = &mut self.effect_orders[index * effect_count..(index + 1) * effect_count];
            mix.used = u8_at(parameter, 0x0C) != 0;
            if mix.used {
                // MixInfo.Update: the effects of the mix, at their
                // processing order.
                mix.mix_id = i32_at(parameter, 0x10);
                orders.fill(-1);
                for (effect_index, effect) in self.effects.iter().enumerate() {
                    if effect.mix_id == mix.mix_id {
                        match orders.get_mut(effect.processing_order as usize) {
                            Some(order) => *order = effect_index as i32,
                            None => break,
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn update_sinks(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), RendererError> {
        let count = self.sinks.len();
        let parameters = input.take(header.check(SINKS_FIELD, count, SINK_SIZE)?)?;
        let statuses = output.section(SINKS_FIELD, count * SINK_STATUS_SIZE)?;
        let mapper = Mapper {
            pools: &self.pools,
            force: self.flags & 1 != 0,
        };
        for ((sink, parameter), status) in self
            .sinks
            .iter_mut()
            .zip(parameters.as_chunks::<SINK_SIZE>().0)
            .zip(statuses.as_chunks_mut::<SINK_STATUS_SIZE>().0)
        {
            let kind = u8_at(parameter, 0x00);
            if sink.kind != kind {
                *sink = Sink::new(kind)?;
            }
            sink.update(parameter, status, &mapper, &mut self.errors);
        }
        Ok(())
    }

    /// UpdatePerformanceBuffer. The renderer keeps no frame history: the
    /// status gives a history size of 0, and the performance buffer starts
    /// with the empty frame header that ends the history.
    fn update_performance(
        &mut self,
        header: &InHeader,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
        performance: &mut [u8],
    ) -> Result<(), RendererError> {
        if header.field(PERFORMANCE_FIELD) != PERFORMANCE_SIZE as u32 {
            return Err(INVALID);
        }
        input.take(PERFORMANCE_SIZE as u64)?;
        output.section(PERFORMANCE_FIELD, PERFORMANCE_STATUS_SIZE)?;
        if self.config.performance_frame_count > 0 {
            let size = if self.revision >= PERFORMANCE_2_REVISION {
                PERFORMANCE_2_HEADER_SIZE
            } else {
                PERFORMANCE_1_HEADER_SIZE
            };
            if let Some(frame_header) = performance.get_mut(..size) {
                frame_header.fill(0);
            }
        }
        Ok(())
    }

    /// One audio frame of a started renderer (Ryujinx AudioRenderSystem.cs,
    /// GenerateCommandList, and the DSP): the command generation, the copy
    /// of the DSP voice states for the updates, and the playback of the
    /// voices.
    pub fn render_frame(&mut self) {
        if !self.active {
            return;
        }
        for pool in &mut self.pools {
            pool.used = false;
        }
        for voice in &mut self.voices {
            voice.plays =
                !voice.should_skip() && voice.generate(&mut self.dsp_states, &mut self.pools);
        }
        self.generate_effects();
        for sink in &mut self.sinks {
            sink.generate(&mut self.pools);
        }
        self.cpu_states.copy_from_slice(&self.dsp_states);

        let wave_buffer_2 = self.revision >= WAVE_BUFFER_2_REVISION;
        let rate = self.config.sample_rate;
        let sample_count = self.config.sample_count;
        for voice in self.voices.iter().filter(|voice| voice.plays) {
            for &id in voice.channels() {
                if let Some(state) = self.dsp_states.get_mut(id) {
                    state.play(voice, rate, sample_count, wave_buffer_2);
                }
            }
        }
        self.elapsed_frames = self.elapsed_frames.wrapping_add(1);
    }

    /// The command generation of the effects of the final mix and of the
    /// used sub mixes (GenerateEffects).
    fn generate_effects(&mut self) {
        let effect_count = self.effects.len();
        if effect_count == 0 {
            return;
        }
        for (index, (mix, orders)) in self
            .mixes
            .iter()
            .zip(self.effect_orders.chunks(effect_count))
            .enumerate()
        {
            let sub_mix = mix.used && mix.mix_id != FINAL_MIX_ID;
            if index != 0 && !sub_mix {
                continue;
            }
            for &order in orders {
                let Some(effect) = usize::try_from(order)
                    .ok()
                    .and_then(|order| self.effects.get_mut(order))
                else {
                    break;
                };
                if !effect.buffer_unmapped && effect.kind != EFFECT_INVALID {
                    effect.generate(&mut self.pools);
                }
            }
        }
    }
}

/// The update of the voices: what each voice reads besides its parameter.
struct VoiceUpdate<'a> {
    revision: u32,
    /// The offset of the fields after the biquad filters.
    shift: usize,
    mapper: Mapper<'a>,
    cpu_states: &'a mut [VoiceState],
    errors: &'a mut ErrorList,
}

impl VoiceUpdate<'_> {
    /// The update of one voice from VoiceInParameter1 or VoiceInParameter2,
    /// and its status (VoiceOutStatus).
    fn update(
        &mut self,
        voice: &mut Voice,
        parameter: &[u8],
        status: &mut [u8],
    ) -> Result<(), RendererError> {
        let shift = self.shift;
        let in_use = u8_at(parameter, 0x09) != 0;
        if self.revision >= CROSSFADE_REVISION && in_use && u8_at(parameter, 0x177) != 0 {
            return Err(INVALID);
        }
        if !in_use {
            return Ok(());
        }
        let channel_count = u32_at(parameter, 0x18) as usize;
        if channel_count == 0 || channel_count > CHANNEL_COUNT_MAX {
            return Err(INVALID);
        }
        let mut ids = [0; CHANNEL_COUNT_MAX];
        for (channel, id) in ids.iter_mut().take(channel_count).enumerate() {
            *id = u32_at(parameter, 0x140 + shift + 4 * channel) as usize;
            if *id >= self.cpu_states.len() {
                return Err(INVALID);
            }
        }

        // UpdateParameters.
        let is_new = u8_at(parameter, 0x08) != 0;
        if is_new {
            voice.initialize();
        }
        voice.in_use = true;
        voice.update_play_state(u8_at(parameter, 0x0A))?;
        voice.sample_format = u8_at(parameter, 0x0B);
        voice.sample_rate = u32_at(parameter, 0x0C);
        voice.channel_count = channel_count;
        voice.pitch = f32::from_bits(u32_at(parameter, 0x1C));
        voice.wave_buffer_count = u32_at(parameter, 0x3C + shift);
        voice.wave_buffer_index = u32_at(parameter, 0x40 + shift);
        voice.channel_resource_ids = ids;
        voice.src_quality = u8_at(parameter, 0x15E + shift);
        if self.revision >= FLUSH_REVISION {
            let flush = u8_at(parameter, 0x159 + shift);
            voice.flush_count = voice.flush_count.wrapping_add(flush);
        }
        voice.decoding_behaviour = if self.revision >= DECODING_BEHAVIOUR_REVISION {
            u16_at(parameter, 0x15C + shift)
        } else {
            0
        };
        // ResetVoiceDropFlag (0x158) clears a flag that Smac never sets.
        let address = u64_at(parameter, 0x48 + shift);
        let size = u64_at(parameter, 0x50 + shift);
        if voice.data_source_state.address != address || voice.data_source_state.size != size {
            let attach = self
                .mapper
                .attach(&mut voice.data_source_state, address, size);
            voice.data_source_state_unmapped = !attach.mapped;
            self.errors.push_address_error(&attach, address);
        }

        // UpdateWaveBuffers.
        if is_new {
            voice.wave_buffers = [WaveBuffer::INITIAL; WAVE_BUFFER_COUNT];
            for &id in &ids[..channel_count] {
                self.cpu_states[id].valid = [false; WAVE_BUFFER_COUNT];
            }
        }
        let valid = self.cpu_states[ids[0]].valid;
        for (index, &valid) in valid.iter().enumerate() {
            let base = 0x60 + shift + index * WAVE_BUFFER_SIZE;
            let wave_buffer = parameter
                .get(base..base + WAVE_BUFFER_SIZE)
                .ok_or(INVALID)?;
            self.update_wave_buffer(voice, index, wave_buffer, valid)?;
        }

        // WriteOutStatus. Smac drops no voices.
        if is_new || voice.is_new {
            voice.is_new = true;
        } else {
            let state = &self.cpu_states[ids[0]];
            put(status, 0x0, &state.played_sample_count.to_le_bytes());
            put(status, 0x8, &state.consumed.to_le_bytes());
        }
        Ok(())
    }

    /// UpdateWaveBuffer, from WaveBufferInternal. `valid` tells whether the
    /// DSP still has the buffer.
    fn update_wave_buffer(
        &mut self,
        voice: &mut Voice,
        index: usize,
        parameter: &[u8],
        valid: bool,
    ) -> Result<(), RendererError> {
        let wave_buffer = &mut voice.wave_buffers[index];
        if !valid && wave_buffer.sent_to_dsp && wave_buffer.buffer.address != 0 {
            wave_buffer.buffer = AddressInfo::EMPTY;
        }
        let sent_to_server = u8_at(parameter, 0x1A) != 0;
        if sent_to_server && !voice.buffer_info_unmapped {
            return Ok(());
        }
        let address = u64_at(parameter, 0x00);
        let size = u64_at(parameter, 0x08);
        let start = u32_at(parameter, 0x10);
        let end = u32_at(parameter, 0x14);
        if !offsets_fit(voice.sample_format, start, end, size)? {
            self.errors.push(RESULT_INVALID_ADDRESS_INFO, address);
            return Ok(());
        }
        let wave_buffer = &mut voice.wave_buffers[index];
        wave_buffer.sent_to_dsp = false;
        wave_buffer.start = start;
        wave_buffer.end = end;
        wave_buffer.looping = u8_at(parameter, 0x18) != 0;
        wave_buffer.end_of_stream = u8_at(parameter, 0x19) != 0;
        wave_buffer.loop_count = i32_at(parameter, 0x1C);
        wave_buffer.loop_start = u32_at(parameter, 0x30);
        wave_buffer.loop_end = u32_at(parameter, 0x34);
        let attach = self.mapper.attach(&mut wave_buffer.buffer, address, size);
        self.errors.push_address_error(&attach, address);
        let mut unmapped = !attach.mapped;
        let context_address = u64_at(parameter, 0x20);
        if voice.sample_format == FORMAT_ADPCM
            && self.revision >= ADPCM_CONTEXT_REVISION
            && context_address != 0
        {
            let context_size = u64_at(parameter, 0x28);
            let attach =
                self.mapper
                    .attach(&mut wave_buffer.context, context_address, context_size);
            self.errors.push_address_error(&attach, context_address);
            unmapped |= !attach.mapped;
        } else {
            wave_buffer.context = AddressInfo::EMPTY;
        }
        voice.buffer_info_unmapped = unmapped;
        Ok(())
    }
}

/// The `N` bytes at `offset`, or zeros past the end.
fn le<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    bytes
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .unwrap_or([0; N])
}

fn u8_at(bytes: &[u8], offset: usize) -> u8 {
    bytes.get(offset).copied().unwrap_or(0)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(le(bytes, offset))
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(le(bytes, offset))
}

fn i32_at(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(le(bytes, offset))
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(le(bytes, offset))
}

/// Writes `value` at `offset`, if it fits.
fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    if let Some(target) = bytes.get_mut(offset..offset + value.len()) {
        target.copy_from_slice(value);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const REVISION_16: u32 = u32::from_le_bytes(*b"REv@");
    const INVALID_UPDATE: RendererError = RendererError::Result(RESULT_INVALID_UPDATE_INFO);
    const POOL_ADDRESS: u64 = 0x10000;
    const POOL_BYTES: u64 = 0x10000;

    fn config(revision: u32, voices: u32, effects: u32, sinks: u32) -> RendererConfig {
        RendererConfig {
            sample_rate: 48_000,
            sample_count: 240,
            mix_buffer_count: 4,
            sub_mix_count: 1,
            voice_count: voices,
            sink_count: sinks,
            effect_count: effects,
            performance_frame_count: 0,
            splitter_count: 0,
            splitter_destination_count: 0,
            revision,
        }
    }

    /// The bytes of an update that changes nothing, for a renderer of
    /// `config`.
    pub(crate) fn empty_update(config: RendererConfig) -> Vec<u8> {
        UpdateInput::new(&RendererState::new(config).unwrap()).bytes()
    }

    /// The sections of an update input, which tests change in place.
    struct UpdateInput {
        revision: u32,
        pools: Vec<u8>,
        channel_resources: Vec<u8>,
        voices: Vec<u8>,
        voice_size: usize,
        effects: Vec<u8>,
        mixes: Vec<u8>,
        sinks: Vec<u8>,
    }

    impl UpdateInput {
        /// An update that changes nothing.
        fn new(state: &RendererState) -> UpdateInput {
            let voice_count = state.voices.len();
            let voice_size = if state.revision >= VOICE_2_REVISION {
                VOICE_2_SIZE
            } else {
                VOICE_1_SIZE
            };
            let mixes = if state.revision >= DIRTY_MIX_REVISION {
                vec![0; MIX_DIRTY_HEADER_SIZE]
            } else {
                vec![0; MIX_SIZE * state.mixes.len()]
            };
            UpdateInput {
                revision: state.config.revision,
                pools: vec![0; POOL_SIZE * state.pools.len()],
                channel_resources: vec![0; CHANNEL_RESOURCE_SIZE * voice_count],
                voices: vec![0; voice_size * voice_count],
                voice_size,
                effects: vec![0; EFFECT_SIZE * state.effects.len()],
                mixes,
                sinks: vec![0; SINK_SIZE * state.sinks.len()],
            }
        }

        fn bytes(&self) -> Vec<u8> {
            let mut header = [0_u32; HEADER_FIELDS];
            header[REVISION_FIELD] = self.revision;
            header[BEHAVIOUR_FIELD] = BEHAVIOUR_SIZE as u32;
            header[POOLS_FIELD] = self.pools.len() as u32;
            header[CHANNEL_RESOURCES_FIELD] = self.channel_resources.len() as u32;
            header[VOICES_FIELD] = self.voices.len() as u32;
            header[EFFECTS_FIELD] = self.effects.len() as u32;
            header[MIXES_FIELD] = self.mixes.len() as u32;
            header[SINKS_FIELD] = self.sinks.len() as u32;
            header[PERFORMANCE_FIELD] = PERFORMANCE_SIZE as u32;
            let mut bytes = vec![0; HEADER_SIZE];
            bytes.extend(self.revision.to_le_bytes());
            bytes.extend([0; BEHAVIOUR_SIZE - 4]);
            for section in [
                &self.pools,
                &self.channel_resources,
                &self.voices,
                &self.effects,
                &self.mixes,
                &self.sinks,
            ] {
                bytes.extend(section);
            }
            bytes.extend([0; PERFORMANCE_SIZE]);
            header[TOTAL_FIELD] = bytes.len() as u32;
            for (index, field) in header.iter().enumerate() {
                put(&mut bytes, 4 * index, &field.to_le_bytes());
            }
            bytes
        }

        fn pool(&mut self, index: usize, address: u64, size: u64, state: u32) {
            let pool = &mut self.pools[index * POOL_SIZE..(index + 1) * POOL_SIZE];
            put(pool, 0x00, &address.to_le_bytes());
            put(pool, 0x08, &size.to_le_bytes());
            put(pool, 0x10, &state.to_le_bytes());
        }

        fn voice(&mut self, index: usize) -> &mut [u8] {
            let size = self.voice_size;
            &mut self.voices[index * size..(index + 1) * size]
        }

        fn effect(&mut self, index: usize) -> &mut [u8] {
            &mut self.effects[index * EFFECT_SIZE..(index + 1) * EFFECT_SIZE]
        }

        fn sink(&mut self, index: usize) -> &mut [u8] {
            &mut self.sinks[index * SINK_SIZE..(index + 1) * SINK_SIZE]
        }

        /// Adds a mix to a version 2 (dirty only) mix update.
        fn mix(&mut self, mix_id: i32, used: bool, buffer_count: u32) {
            let mut mix = vec![0; MIX_SIZE];
            put(&mut mix, 0x08, &buffer_count.to_le_bytes());
            mix[0x0C] = used.into();
            put(&mut mix, 0x10, &mix_id.to_le_bytes());
            put(&mut mix, 0x924, &UNUSED_MIX_ID.to_le_bytes());
            self.mixes.extend(mix);
            let count = u32_at(&self.mixes, 4) + 1;
            put(&mut self.mixes, 4, &count.to_le_bytes());
        }

        /// Removes the mixes of a version 2 mix update.
        fn clear_mixes(&mut self) {
            self.mixes = vec![0; MIX_DIRTY_HEADER_SIZE];
        }
    }

    /// Sets a voice of version 2 in use, with one channel at 48 kHz and PCM
    /// int16 wave buffers of (address, samples) that are not sent yet. The
    /// other wave buffer slots are sent, as libnx sends them
    /// (audio/voice.c, audrvVoiceInit).
    fn pcm_voice(voice: &mut [u8], play_state: u8, buffers: &[(u64, u32)]) {
        for index in buffers.len()..WAVE_BUFFER_COUNT {
            voice[0x78 + index * WAVE_BUFFER_SIZE + 0x1A] = 1;
        }
        voice[0x08] = 1;
        voice[0x09] = 1;
        voice[0x0A] = play_state;
        voice[0x0B] = FORMAT_PCM_INT16;
        put(voice, 0x0C, &48_000_u32.to_le_bytes());
        put(voice, 0x18, &1_u32.to_le_bytes());
        put(voice, 0x1C, &1.0_f32.to_le_bytes());
        put(voice, 0x54, &(buffers.len() as u32).to_le_bytes());
        for (index, &(address, samples)) in buffers.iter().enumerate() {
            let base = 0x78 + index * WAVE_BUFFER_SIZE;
            put(voice, base, &address.to_le_bytes());
            put(voice, base + 0x08, &(2 * u64::from(samples)).to_le_bytes());
            put(voice, base + 0x14, &samples.to_le_bytes());
        }
    }

    /// The voice as the program sends it after the first update: not new,
    /// with its wave buffers sent.
    fn sent(voice: &mut [u8]) {
        voice[0x08] = 0;
        for index in 0..WAVE_BUFFER_COUNT {
            voice[0x78 + index * WAVE_BUFFER_SIZE + 0x1A] = 1;
        }
    }

    /// Runs an update with a large output, and gives the output.
    fn update(state: &mut RendererState, input: &UpdateInput) -> Result<Vec<u8>, RendererError> {
        let mut output = vec![0xAA; 0x1000];
        state.update(&input.bytes(), &mut output, &mut [])?;
        Ok(output)
    }

    /// The offset of a section of the output, which has the sections in
    /// the order of the console.
    fn section(output: &[u8], field: usize) -> usize {
        let order = [
            POOLS_FIELD,
            VOICES_FIELD,
            EFFECTS_FIELD,
            SINKS_FIELD,
            PERFORMANCE_FIELD,
            BEHAVIOUR_FIELD,
            RENDER_INFO_FIELD,
        ];
        let before = order.iter().take_while(|&&f| f != field);
        HEADER_SIZE
            + before
                .map(|&f| u32_at(output, 4 * f) as usize)
                .sum::<usize>()
    }

    /// The played sample count and the consumed wave buffers of a voice.
    fn voice_status(output: &[u8], index: usize) -> (u64, u32) {
        let base = section(output, VOICES_FIELD) + index * VOICE_STATUS_SIZE;
        (u64_at(output, base), u32_at(output, base + 8))
    }

    fn pool_status(output: &[u8], index: usize) -> u32 {
        u32_at(
            output,
            section(output, POOLS_FIELD) + index * POOL_STATUS_SIZE,
        )
    }

    fn effect_status(output: &[u8], index: usize) -> u8 {
        output[section(output, EFFECTS_FIELD) + index * EFFECT_2_STATUS_SIZE]
    }

    /// The error count and the first error.
    fn errors(output: &[u8]) -> (u32, u32, u64) {
        let base = section(output, BEHAVIOUR_FIELD);
        (
            u32_at(output, base + 0xA0),
            u32_at(output, base),
            u64_at(output, base + 8),
        )
    }

    fn elapsed_frames(output: &[u8]) -> u64 {
        u64_at(output, section(output, RENDER_INFO_FIELD))
    }

    #[test]
    fn revisions_have_numbers() {
        assert_eq!(revision_number(u32::from_le_bytes(*b"REV9")), Some(9));
        assert_eq!(revision_number(REVISION_16), Some(16));
        assert_eq!(revision_number(u32::from_le_bytes(*b"REV@")), Some(16));
        assert_eq!(revision_number(u32::from_le_bytes(*b"REvA")), None);
        assert_eq!(revision_number(u32::from_le_bytes(*b"REV/")), None);
        assert_eq!(revision_number(u32::from_le_bytes(*b"XEV1")), None);
    }

    #[test]
    fn the_config_comes_from_the_parameter() {
        let mut bytes = vec![0; RendererConfig::SIZE];
        put(&mut bytes, 0x00, &48_000_u32.to_le_bytes());
        put(&mut bytes, 0x10, &24_u32.to_le_bytes());
        put(&mut bytes, 0x30, &REVISION_16.to_le_bytes());
        let config = RendererConfig::parse(&bytes).unwrap();
        assert_eq!(config.sample_rate, 48_000);
        assert_eq!(config.voice_count, 24);
        assert_eq!(config.revision, REVISION_16);
        assert_eq!(
            RendererConfig::parse(&bytes[..RendererConfig::SIZE - 1]),
            None
        );
    }

    /// An update with no objects gives the header and the status sections
    /// that every update has.
    #[test]
    fn a_header_only_update_gives_the_header_and_the_status() {
        let mut state = RendererState::new(config(REVISION_16, 0, 0, 0)).unwrap();
        let input = UpdateInput::new(&state);
        let output = update(&mut state, &input).unwrap();
        let field = |field: usize| u32_at(&output, 4 * field);
        assert_eq!(field(REVISION_FIELD), REVISION_16);
        assert_eq!(field(BEHAVIOUR_FIELD), 0xB0);
        assert_eq!(field(POOLS_FIELD), 0);
        assert_eq!(field(VOICES_FIELD), 0);
        assert_eq!(field(EFFECTS_FIELD), 0);
        assert_eq!(field(SINKS_FIELD), 0);
        assert_eq!(field(PERFORMANCE_FIELD), 0x10);
        assert_eq!(field(RENDER_INFO_FIELD), 0x10);
        assert_eq!(field(TOTAL_FIELD), 0x40 + 0x10 + 0xB0 + 0x10);
        assert_eq!(errors(&output).0, 0);
        assert_eq!(elapsed_frames(&output), 0);
        // The output after the sections is zero.
        assert!(output[0x110..].iter().all(|&byte| byte == 0));
    }

    /// Revision 1 has the version 1 formats, no splitters and no render
    /// info.
    #[test]
    fn revision_1_has_the_version_1_formats() {
        let revision = u32::from_le_bytes(*b"REV1");
        let mut state = RendererState::new(config(revision, 1, 1, 0)).unwrap();
        let input = UpdateInput::new(&state);
        assert_eq!(input.voices.len(), VOICE_1_SIZE);
        assert_eq!(input.mixes.len(), 2 * MIX_SIZE);
        let output = update(&mut state, &input).unwrap();
        let field = |field: usize| u32_at(&output, 4 * field);
        assert_eq!(field(POOLS_FIELD), 5 * 0x10);
        assert_eq!(field(VOICES_FIELD), 0x10);
        assert_eq!(field(EFFECTS_FIELD), 0x10);
        assert_eq!(field(RENDER_INFO_FIELD), 0);
        assert_eq!(field(TOTAL_FIELD), 0x40 + 0x50 + 0x10 + 0x10 + 0x10 + 0xB0);
    }

    #[test]
    fn memory_pools_attach_and_detach() {
        let mut state = RendererState::new(config(REVISION_16, 0, 1, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(pool_status(&output, 0), POOL_ATTACHED);

        // Other states give no status.
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_ATTACHED);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(pool_status(&output, 0), 0);

        // A detach of another range, and an attach of a range that is not
        // in pages, are errors.
        input.pool(0, POOL_ADDRESS, 0x1000, POOL_REQUEST_DETACH);
        assert_eq!(update(&mut state, &input), Err(INVALID_UPDATE));
        input.pool(0, POOL_ADDRESS + 1, POOL_BYTES, POOL_REQUEST_ATTACH);
        assert_eq!(update(&mut state, &input), Err(INVALID_UPDATE));

        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_DETACH);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(pool_status(&output, 0), POOL_DETACHED);
    }

    /// A pool that an enabled effect reads in a frame does not detach, and
    /// the effect states follow the usage of the effect.
    #[test]
    fn a_pool_in_use_does_not_detach() {
        let mut state = RendererState::new(config(REVISION_16, 0, 1, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        // A new enabled delay of the final mix, with its work buffer in
        // the pool, and 2 channels.
        let effect = input.effect(0);
        effect[0x00] = EFFECT_DELAY;
        effect[0x01] = 1;
        effect[0x02] = 1;
        put(effect, 0x04, &FINAL_MIX_ID.to_le_bytes());
        put(effect, 0x08, &POOL_ADDRESS.to_le_bytes());
        put(effect, 0x10, &0x1000_u64.to_le_bytes());
        put(effect, 0x18, &0_u32.to_le_bytes());
        put(effect, 0x2C, &2_u16.to_le_bytes());
        put(effect, 0x2E, &2_u16.to_le_bytes());
        input.mix(FINAL_MIX_ID, true, 2);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(effect_status(&output, 0), EFFECT_ENABLED);
        assert_eq!(errors(&output).0, 0);

        state.start();
        state.render_frame();
        input.clear_mixes();
        input.effect(0)[0x01] = 0;
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_DETACH);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(pool_status(&output, 0), 0);
        assert_eq!(effect_status(&output, 0), EFFECT_ENABLED);

        // Disabled, the effect reads no buffer in the next frame.
        input.effect(0)[0x02] = 0;
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_ATTACHED);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(effect_status(&output, 0), EFFECT_ENABLED);
        state.render_frame();
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_DETACH);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(pool_status(&output, 0), POOL_DETACHED);
        assert_eq!(effect_status(&output, 0), EFFECT_DISABLED);
    }

    /// A voice plays its two wave buffers of 300 samples, 240 samples in
    /// each frame. An update gives the state of the DSP at the start of
    /// the last frame.
    #[test]
    fn a_voice_plays_its_wave_buffers() {
        let mut state = RendererState::new(config(REVISION_16, 1, 0, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        pcm_voice(
            input.voice(0),
            0,
            &[(POOL_ADDRESS, 300), (POOL_ADDRESS + 0x1000, 300)],
        );
        let output = update(&mut state, &input).unwrap();
        assert_eq!(voice_status(&output, 0), (0, 0));
        assert_eq!(errors(&output).0, 0);

        // Updates do not play.
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_ATTACHED);
        sent(input.voice(0));
        let output = update(&mut state, &input).unwrap();
        assert_eq!(voice_status(&output, 0), (0, 0));

        state.start();
        let mut statuses = Vec::new();
        for _ in 0..5 {
            state.render_frame();
            let output = update(&mut state, &input).unwrap();
            statuses.push(voice_status(&output, 0));
        }
        assert_eq!(statuses, [(0, 0), (240, 0), (480, 1), (600, 2), (600, 2)]);
        assert_eq!(elapsed_frames(&update(&mut state, &input).unwrap()), 5);
    }

    /// A stopped voice does not play. A voice that stops consumes its wave
    /// buffers and plays from the start.
    #[test]
    fn a_stopped_voice_does_not_play() {
        let mut state = RendererState::new(config(REVISION_16, 1, 0, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        pcm_voice(
            input.voice(0),
            1,
            &[(POOL_ADDRESS, 300), (POOL_ADDRESS + 0x1000, 300)],
        );
        update(&mut state, &input).unwrap();
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_ATTACHED);
        sent(input.voice(0));
        state.start();
        for _ in 0..3 {
            state.render_frame();
            let output = update(&mut state, &input).unwrap();
            assert_eq!(voice_status(&output, 0), (0, 0));
        }

        // Started, then stopped.
        input.voice(0)[0x0A] = 0;
        update(&mut state, &input).unwrap();
        state.render_frame();
        state.render_frame();
        let output = update(&mut state, &input).unwrap();
        assert_eq!(voice_status(&output, 0), (240, 0));
        input.voice(0)[0x0A] = 1;
        update(&mut state, &input).unwrap();
        state.render_frame();
        let output = update(&mut state, &input).unwrap();
        assert_eq!(voice_status(&output, 0), (0, 2));
    }

    /// A wave buffer in no memory pool gives an InvalidAddressInfo error,
    /// and its voice does not play. While a voice is unmapped, the update
    /// takes each of its wave buffers again, and the three empty ones (at
    /// address 0) give errors too.
    #[test]
    fn a_wave_buffer_outside_the_pools_is_an_error() {
        let mut state = RendererState::new(config(REVISION_16, 1, 0, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        pcm_voice(input.voice(0), 0, &[(POOL_ADDRESS, 300)]);
        let output = update(&mut state, &input).unwrap();
        assert_eq!(
            errors(&output),
            (4, RESULT_INVALID_ADDRESS_INFO, POOL_ADDRESS)
        );
        sent(input.voice(0));
        state.start();
        state.render_frame();
        state.render_frame();
        let output = update(&mut state, &input).unwrap();
        assert_eq!(voice_status(&output, 0), (0, 0));
    }

    /// Revision 16 refuses a voice with a crossfade curve.
    #[test]
    fn a_crossfade_curve_is_an_error() {
        let mut state = RendererState::new(config(REVISION_16, 1, 0, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        pcm_voice(input.voice(0), 0, &[]);
        input.voice(0)[0x177] = 1;
        assert_eq!(update(&mut state, &input), Err(INVALID_UPDATE));
    }

    /// A circular buffer sink gives the offset that the DSP wrote two
    /// frames ago.
    #[test]
    fn a_circular_buffer_sink_gives_its_written_offset() {
        let mut state = RendererState::new(config(REVISION_16, 0, 1, 1)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        let sink = input.sink(0);
        sink[0x00] = SINK_CIRCULAR_BUFFER;
        sink[0x01] = 1;
        put(sink, 0x20, &POOL_ADDRESS.to_le_bytes());
        put(sink, 0x28, &0x1000_u32.to_le_bytes());
        put(sink, 0x2C, &2_u32.to_le_bytes());
        put(sink, 0x30, &240_u32.to_le_bytes());
        update(&mut state, &input).unwrap();
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_ATTACHED);
        state.start();
        let mut offsets = Vec::new();
        for _ in 0..7 {
            state.render_frame();
            let output = update(&mut state, &input).unwrap();
            offsets.push(u32_at(&output, section(&output, SINKS_FIELD)));
        }
        // 960 bytes in each frame, in a buffer of 4096 bytes.
        assert_eq!(offsets, [0, 0, 960, 1920, 2880, 3840, 704]);
    }

    #[test]
    fn an_update_of_another_revision_is_an_error() {
        let mut state = RendererState::new(config(REVISION_16, 0, 0, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.revision = u32::from_le_bytes(*b"REv?");
        assert_eq!(update(&mut state, &input), Err(INVALID_UPDATE));
        // The letter can differ.
        input.revision = u32::from_le_bytes(*b"REV@");
        assert!(update(&mut state, &input).is_ok());
        // An unknown revision opens no renderer.
        let unknown = config(u32::from_le_bytes(*b"REvA"), 0, 0, 0);
        assert_eq!(
            RendererState::new(unknown).err(),
            Some(RendererError::Result(RESULT_OPERATION_FAILED))
        );
    }

    /// Each truncated input and each short output gives an error.
    #[test]
    fn truncated_input_is_an_error() {
        let mut state = RendererState::new(config(REVISION_16, 2, 2, 1)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.pool(0, POOL_ADDRESS, POOL_BYTES, POOL_REQUEST_ATTACH);
        pcm_voice(input.voice(0), 0, &[(POOL_ADDRESS, 300)]);
        input.effect(1)[0x00] = EFFECT_LIMITER;
        input.sink(0)[0x00] = SINK_DEVICE;
        input.mix(FINAL_MIX_ID, true, 2);
        let bytes = input.bytes();
        let mut output = vec![0; 0x1000];
        for length in 0..bytes.len() {
            let result = state.update(&bytes[..length], &mut output, &mut []);
            assert_eq!(result, Err(INVALID_UPDATE), "{length} bytes");
        }
        state.update(&bytes, &mut output, &mut []).unwrap();
        let total = u32_at(&output, 4 * TOTAL_FIELD) as usize;
        for length in 0..total {
            let result = state.update(&bytes, &mut output[..length], &mut []);
            assert_eq!(result, Err(INVALID_UPDATE), "{length} bytes of output");
        }
        state.update(&bytes, &mut output[..total], &mut []).unwrap();
    }

    /// Values that no source documents are unsupported.
    #[test]
    fn unknown_types_are_unsupported() {
        let mut state = RendererState::new(config(REVISION_16, 0, 1, 0)).unwrap();
        let mut input = UpdateInput::new(&state);
        input.effect(0)[0x00] = 10;
        assert!(matches!(
            update(&mut state, &input),
            Err(RendererError::Unsupported(_))
        ));
    }
}

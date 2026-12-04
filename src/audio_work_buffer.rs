// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// The formula of the work buffer size is ported from Ryujinx
// (https://git.ryujinx.app/projects/Ryubing.git: src/Ryujinx.Audio, the
// files that the comments below name), under its license:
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

//! The work buffer size of the audio renderer: the value of
//! IAudioRendererManager GetWorkBufferSize (command 1).
//!
//! The program gives the parameters of the renderer that it wants
//! (AudioRendererParameterInternal), and allocates a work buffer of this
//! size for it. The size is that of Ryujinx (Renderer/Server/
//! AudioRenderSystem.cs, GetWorkBufferSize): the sum of the arrays of the
//! renderer, each one at its alignment, in the order of Ryujinx.
//!
//! The element sizes are the sizes of the Ryujinx C# structs
//! (`Unsafe.SizeOf`). A struct with `StructLayout(Size = ...)` has that
//! size, which the Ryujinx tests check. The sizes of `VoiceInfo` and
//! `VoiceState` come from the sequential layout of their fields, because
//! their structs give no size.
//!
//! The parameters come from the guest. The arithmetic is in `u64` and
//! saturates, so large counts give a large size and never a panic.

/// The size of AudioRendererParameterInternal (Switchbrew
/// Audio_services; Eden common/audio_renderer_parameter.h).
pub const PARAMETER_SIZE: usize = 0x34;

/// The newest revision of the renderer that Ryujinx knows
/// (Renderer/Server/BehaviourInfo.cs, LastRevision = REV15). A higher
/// revision has all the features of this one.
pub const NEWEST_REVISION: u32 = 15;

/// REV2 adds splitters (BehaviourInfo.IsSplitterSupported).
const SPLITTER_REVISION: u32 = 2;

/// REV5 adds the splitter bug fix (BehaviourInfo.IsSplitterBugFixed).
const SPLITTER_BUG_FIX_REVISION: u32 = 5;

/// REV5 adds version 2 of the performance metrics
/// (BehaviourInfo.GetPerformanceMetricsDataFormat).
const PERFORMANCE_METRICS_VERSION_2_REVISION: u32 = 5;

/// REV12 adds biquad filters to splitter destinations
/// (BehaviourInfo.IsBiquadFilterParameterForSplitterEnabled).
const SPLITTER_BIQUAD_FILTER_REVISION: u32 = 12;

/// The maximum number of channels of a voice (Constants.cs,
/// VoiceChannelCountMax).
const VOICE_CHANNEL_COUNT_MAX: u64 = 6;

/// The number of wave buffers of a voice (Constants.cs,
/// VoiceWaveBufferCount).
const VOICE_WAVE_BUFFER_COUNT: u64 = 4;

/// The number of samples of one renderer update at 48 kHz (Constants.cs,
/// TargetSampleCount).
const TARGET_SAMPLE_COUNT: u64 = 240;

/// The default alignment of buffers (Constants.cs, BufferAlignment).
const BUFFER_ALIGNMENT: u64 = 0x40;

/// The alignment of the whole work buffer (Constants.cs,
/// WorkBufferAlignment).
const WORK_BUFFER_ALIGNMENT: u64 = 0x1000;

/// The alignment of the performance metrics buffer (Constants.cs,
/// PerformanceMetricsPerFramesSizeAlignment).
const PERFORMANCE_METRICS_ALIGNMENT: u64 = 0x100;

/// The alignment of the arrays of `int` and `float`.
const SCALAR_ALIGNMENT: u64 = 0x10;

/// The alignment of the arrays of structs. All the structs that the size
/// counts have the alignment 0x10 (their `Alignment` or `Align`).
const STRUCT_ALIGNMENT: u64 = 0x10;

/// The size of an `int`, a `uint` and a `float`.
const SCALAR_SIZE: u64 = 4;

/// Renderer/Server/Voice/VoiceInfo.cs: sequential fields, end at 0x213,
/// alignment 8 (from AddressInfo).
const VOICE_INFO_SIZE: u64 = 0x218;

/// Renderer/Server/Voice/VoiceChannelResource.cs: StructLayout Size.
const VOICE_CHANNEL_RESOURCE_SIZE: u64 = 0xd0;

/// Renderer/Common/VoiceState.cs: sequential fields, end at 0xd4 + 4,
/// alignment 8 (from PlayedSampleCount).
const VOICE_STATE_SIZE: u64 = 0xd8;

/// Renderer/Server/Mix/MixInfo.cs: StructLayout Size.
const MIX_INFO_SIZE: u64 = 0x940;

/// Renderer/Server/MemoryPool/MemoryPoolInfo.cs: StructLayout Size.
const MEMORY_POOL_INFO_SIZE: u64 = 0x20;

/// Renderer/Server/Splitter/SplitterState.cs: StructLayout Size.
const SPLITTER_STATE_SIZE: u64 = 0x20;

/// Renderer/Server/Splitter/SplitterDestinationVersion1.cs: StructLayout
/// Size.
const SPLITTER_DESTINATION_VERSION_1_SIZE: u64 = 0xe0;

/// Renderer/Server/Splitter/SplitterDestinationVersion2.cs: StructLayout
/// Size.
const SPLITTER_DESTINATION_VERSION_2_SIZE: u64 = 0x128;

/// Renderer/Dsp/State/BiquadFilterState.cs: StructLayout Size.
const BIQUAD_FILTER_STATE_SIZE: u64 = 0x20;

/// The biquad filter states of one splitter destination
/// (Renderer/Server/Splitter/SplitterContext.cs, BqfStatesPerDestination).
const BIQUAD_FILTER_STATES_PER_DESTINATION: u64 = 4;

/// The number of detail entries in one performance frame
/// (Renderer/Server/Performance/PerformanceManagerGeneric.cs,
/// MaxFrameDetailCount).
const PERFORMANCE_DETAIL_COUNT: u64 = 100;

/// The sizes of the structs of one version of the performance metrics.
struct PerformanceLayout {
    header: u64,
    entry: u64,
    detail: u64,
}

/// Version 1: Renderer/Server/Performance/PerformanceFrameHeaderVersion1.cs,
/// PerformanceEntryVersion1.cs and PerformanceDetailVersion1.cs
/// (StructLayout Size).
const PERFORMANCE_VERSION_1: PerformanceLayout = PerformanceLayout {
    header: 0x18,
    entry: 0x10,
    detail: 0x10,
};

/// Version 2: Renderer/Server/Performance/PerformanceFrameHeaderVersion2.cs,
/// PerformanceEntryVersion2.cs and PerformanceDetailVersion2.cs
/// (StructLayout Size).
const PERFORMANCE_VERSION_2: PerformanceLayout = PerformanceLayout {
    header: 0x30,
    entry: 0x18,
    detail: 0x18,
};

/// The parameters of an audio renderer: AudioRendererParameterInternal
/// (Switchbrew Audio_services; Eden common/audio_renderer_parameter.h).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioRendererParameter {
    pub sample_rate: u32,
    pub sample_count: u32,
    pub mix_buffer_count: u32,
    pub sub_mix_count: u32,
    pub voice_count: u32,
    pub sink_count: u32,
    pub effect_count: u32,
    pub performance_frame_count: u32,
    pub voice_drop_enabled: u8,
    /// The byte at 0x21. Its meaning is unknown (Eden unk_21).
    pub unknown_21: u8,
    pub rendering_device: u8,
    pub execution_mode: u8,
    pub splitter_count: u32,
    pub splitter_destination_count: u32,
    pub external_context_size: u32,
    /// The revision tag: see `revision_number`.
    pub revision: u32,
}

impl AudioRendererParameter {
    /// Reads the parameters from the first `PARAMETER_SIZE` bytes, or gives
    /// `None` if `bytes` is shorter.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..PARAMETER_SIZE)?;
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Some(AudioRendererParameter {
            sample_rate: u32_at(0x0),
            sample_count: u32_at(0x4),
            mix_buffer_count: u32_at(0x8),
            sub_mix_count: u32_at(0xc),
            voice_count: u32_at(0x10),
            sink_count: u32_at(0x14),
            effect_count: u32_at(0x18),
            performance_frame_count: u32_at(0x1c),
            voice_drop_enabled: bytes[0x20],
            unknown_21: bytes[0x21],
            rendering_device: bytes[0x22],
            execution_mode: bytes[0x23],
            splitter_count: u32_at(0x24),
            splitter_destination_count: u32_at(0x28),
            external_context_size: u32_at(0x2c),
            revision: u32_at(0x30),
        })
    }
}

/// The revision number of a revision tag, or `None` if the tag is not
/// valid.
///
/// The tag is four ASCII bytes in memory order: 'R', 'E', 'V' or 'v', and
/// then '0' plus the number. Switch 1 programs send 'V'. Switch 2 programs
/// send 'v'.
pub fn revision_number(revision: u32) -> Option<u32> {
    match revision.to_le_bytes() {
        [b'R', b'E', b'V' | b'v', number] if number >= b'0' => Some(u32::from(number - b'0')),
        _ => None,
    }
}

/// The work buffer size for `parameter`, in bytes.
///
/// A revision above `NEWEST_REVISION` counts as `NEWEST_REVISION`. A tag
/// that `revision_number` rejects counts as revision 0, which has no
/// revision features. The service checks the tag before it calls this
/// function.
pub fn work_buffer_size(parameter: &AudioRendererParameter) -> u64 {
    align_up(unaligned_size(parameter), WORK_BUFFER_ALIGNMENT)
}

/// The sum of the arrays, before the alignment of the whole work buffer.
fn unaligned_size(parameter: &AudioRendererParameter) -> u64 {
    let revision = revision_number(parameter.revision).map_or(0, |n| n.min(NEWEST_REVISION));
    let sample_count = u64::from(parameter.sample_count);
    let mix_buffer_count = u64::from(parameter.mix_buffer_count);
    let sub_mix_count = u64::from(parameter.sub_mix_count);
    let voice_count = u64::from(parameter.voice_count);
    let sink_count = u64::from(parameter.sink_count);
    let effect_count = u64::from(parameter.effect_count);
    let splitter_count = u64::from(parameter.splitter_count);
    let destination_count = u64::from(parameter.splitter_destination_count);
    let performance_frame_count = u64::from(parameter.performance_frame_count);

    let mix_count = sub_mix_count.saturating_add(1);
    let memory_pool_count =
        effect_count.saturating_add(voice_count.saturating_mul(VOICE_WAVE_BUFFER_COUNT));
    let channel_count = VOICE_CHANNEL_COUNT_MAX.saturating_add(mix_buffer_count);

    let mut size = 0;

    // The mix buffers, the upsampler and the depop buffer.
    size = add_array(
        size,
        SCALAR_SIZE,
        sample_count.saturating_mul(channel_count),
        SCALAR_ALIGNMENT,
    );
    size = add_array(
        size,
        SCALAR_SIZE,
        TARGET_SAMPLE_COUNT
            .saturating_mul(channel_count)
            .saturating_mul(sink_count.saturating_add(sub_mix_count)),
        SCALAR_ALIGNMENT,
    );
    size = add_array(
        size,
        SCALAR_SIZE,
        align_up(mix_buffer_count, BUFFER_ALIGNMENT),
        BUFFER_ALIGNMENT,
    );

    // The voices: the infos, the sort order, the channel resources and the
    // states.
    size = add_array(size, VOICE_INFO_SIZE, voice_count, STRUCT_ALIGNMENT);
    size = add_array(size, SCALAR_SIZE, voice_count, SCALAR_ALIGNMENT);
    size = add_array(
        size,
        VOICE_CHANNEL_RESOURCE_SIZE,
        voice_count,
        STRUCT_ALIGNMENT,
    );
    size = add_array(size, VOICE_STATE_SIZE, voice_count, STRUCT_ALIGNMENT);

    // The mixes: the infos, the effect order of each mix, and the mix
    // order.
    size = add_array(size, MIX_INFO_SIZE, mix_count, STRUCT_ALIGNMENT);
    size = add_array(
        size,
        SCALAR_SIZE,
        effect_count.saturating_mul(mix_count),
        SCALAR_ALIGNMENT,
    );
    size = add_array(size, SCALAR_SIZE, mix_count, SCALAR_ALIGNMENT);

    // The graph of the mixes, which sorts them for the splitters.
    if revision >= SPLITTER_REVISION {
        let graph = node_states_size(mix_count).saturating_add(edge_matrix_size(mix_count));
        size = size.saturating_add(align_up(graph, SCALAR_ALIGNMENT));
    }

    size = add_array(
        size,
        MEMORY_POOL_INFO_SIZE,
        memory_pool_count,
        STRUCT_ALIGNMENT,
    );

    // The splitters (SplitterContext.GetWorkBufferSize).
    if revision >= SPLITTER_REVISION {
        size = add_array(size, SPLITTER_STATE_SIZE, splitter_count, STRUCT_ALIGNMENT);
        let destination_size = if revision >= SPLITTER_BIQUAD_FILTER_REVISION {
            SPLITTER_DESTINATION_VERSION_2_SIZE
        } else {
            SPLITTER_DESTINATION_VERSION_1_SIZE
        };
        size = add_array(size, destination_size, destination_count, STRUCT_ALIGNMENT);
        if revision >= SPLITTER_BUG_FIX_REVISION {
            size = add_array(size, SCALAR_SIZE, destination_count, SCALAR_ALIGNMENT);
        }
    }
    if revision >= SPLITTER_BIQUAD_FILTER_REVISION && splitter_count > 0 && destination_count > 0 {
        size = add_array(
            size,
            BIQUAD_FILTER_STATE_SIZE,
            destination_count.saturating_mul(BIQUAD_FILTER_STATES_PER_DESTINATION),
            SCALAR_ALIGNMENT,
        );
    }

    // The voice states of the DSP.
    size = add_array(size, VOICE_STATE_SIZE, voice_count, STRUCT_ALIGNMENT);

    // The performance metrics: the current frame and the history frames,
    // and 0xc bytes more.
    if performance_frame_count > 0 {
        let layout = if revision >= PERFORMANCE_METRICS_VERSION_2_REVISION {
            &PERFORMANCE_VERSION_2
        } else {
            &PERFORMANCE_VERSION_1
        };
        // PerformanceManagerGeneric.GetEntryCount: one entry for each
        // voice, effect, sub mix and sink, and one for the final mix.
        let entry_count = voice_count
            .saturating_add(effect_count)
            .saturating_add(sub_mix_count)
            .saturating_add(sink_count)
            .saturating_add(1);
        let frame_size = layout
            .entry
            .saturating_mul(entry_count)
            .saturating_add(layout.detail * PERFORMANCE_DETAIL_COUNT)
            .saturating_add(layout.header);
        let metrics_size = frame_size
            .saturating_mul(performance_frame_count.saturating_add(1))
            .saturating_add(0xc);
        size = size.saturating_add(align_up(metrics_size, PERFORMANCE_METRICS_ALIGNMENT));
    }

    size
}

/// The size of the node states of the mix graph for `node_count` nodes
/// (Renderer/Common/NodeStates.cs, GetWorkBufferSize): a stack of
/// `node_count` squared `int`s, 0xc bytes for each node, and two edge
/// matrices.
fn node_states_size(node_count: u64) -> u64 {
    node_count
        .saturating_mul(node_count)
        .saturating_mul(SCALAR_SIZE)
        .saturating_add(node_count.saturating_mul(0xc))
        .saturating_add(edge_matrix_size(node_count).saturating_mul(2))
}

/// The size of an edge matrix for `node_count` nodes
/// (Renderer/Common/EdgeMatrix.cs, GetWorkBufferSize): one byte for each
/// pair of nodes, at the buffer alignment.
fn edge_matrix_size(node_count: u64) -> u64 {
    align_up(node_count.saturating_mul(node_count), BUFFER_ALIGNMENT)
}

/// Adds an array of `count` elements of `element_size` bytes at
/// `alignment` to `size` (Renderer/Common/WorkBufferAllocator.cs,
/// GetTargetSize).
fn add_array(size: u64, element_size: u64, count: u64, alignment: u64) -> u64 {
    align_up(size, alignment).saturating_add(element_size.saturating_mul(count))
}

/// Rounds `value` up to `alignment`, a power of two (Ryujinx.Common
/// BitUtils.AlignUp). A value near `u64::MAX` gives the largest aligned
/// value.
fn align_up(value: u64, alignment: u64) -> u64 {
    value.saturating_add(alignment - 1) & !(alignment - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The revision tag "RE" + `letter` + ('0' + `number`).
    fn tag(letter: u8, number: u8) -> u32 {
        u32::from_le_bytes([b'R', b'E', letter, b'0' + number])
    }

    #[test]
    fn parse_reads_each_field_at_its_offset() {
        let mut bytes = [0u8; PARAMETER_SIZE + 1];
        let words = [
            (0x0, 1),
            (0x4, 2),
            (0x8, 3),
            (0xc, 4),
            (0x10, 5),
            (0x14, 6),
            (0x18, 7),
            (0x1c, 8),
            (0x24, 9),
            (0x28, 10),
            (0x2c, 11),
            (0x30, tag(b'v', 16)),
        ];
        for (at, value) in words {
            bytes[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
        }
        bytes[0x20..0x24].copy_from_slice(&[1, 2, 3, 4]);
        let parameter = AudioRendererParameter::parse(&bytes).unwrap();
        assert_eq!(
            parameter,
            AudioRendererParameter {
                sample_rate: 1,
                sample_count: 2,
                mix_buffer_count: 3,
                sub_mix_count: 4,
                voice_count: 5,
                sink_count: 6,
                effect_count: 7,
                performance_frame_count: 8,
                voice_drop_enabled: 1,
                unknown_21: 2,
                rendering_device: 3,
                execution_mode: 4,
                splitter_count: 9,
                splitter_destination_count: 10,
                external_context_size: 11,
                revision: tag(b'v', 16),
            }
        );
        assert_eq!(
            AudioRendererParameter::parse(&bytes[..PARAMETER_SIZE - 1]),
            None
        );
    }

    /// REV1: no splitters and no performance metrics.
    #[test]
    fn revision_1_has_no_splitters() {
        // sample count 240, 2 mix buffers, 0 sub mixes (1 mix), 1 voice,
        // 1 sink, 0 effects, 4 memory pools (0 + 1 * 4). Running sums:
        // mix buffers   4 * 240 * 8            -> 0x1e00
        // upsampler     4 * 240 * 8 * 1        -> 0x3c00
        // depop         4 * 0x40               -> 0x3d00
        // voice infos   0x218                  -> 0x3f18
        // sort order    (0x3f20) + 4           -> 0x3f24
        // channels      (0x3f30) + 0xd0        -> 0x4000
        // voice states  0xd8                   -> 0x40d8
        // mix infos     (0x40e0) + 0x940       -> 0x4a20
        // effect order  0, mix order 4         -> 0x4a24
        // memory pools  (0x4a30) + 4 * 0x20    -> 0x4ab0
        // DSP states    0xd8                   -> 0x4b88
        let parameter = AudioRendererParameter {
            sample_count: 240,
            mix_buffer_count: 2,
            sub_mix_count: 0,
            voice_count: 1,
            sink_count: 1,
            effect_count: 0,
            performance_frame_count: 0,
            splitter_count: 0,
            splitter_destination_count: 0,
            revision: tag(b'V', 1),
            ..AudioRendererParameter::default()
        };
        assert_eq!(unaligned_size(&parameter), 0x4b88);
        assert_eq!(work_buffer_size(&parameter), 0x5000);
    }

    /// REV2: splitters with version 1 destinations, version 1 performance
    /// metrics, and no splitter bug fix.
    #[test]
    fn revision_2_has_splitters_and_version_1_metrics() {
        // sample count 240, 6 mix buffers, 1 mix, 4 voices, 1 sink,
        // 0 effects, 2 performance frames, 1 splitter, 2 destinations,
        // 16 memory pools. Running sums:
        // mix buffers   4 * 240 * 12           -> 0x2d00
        // upsampler     4 * 240 * 12 * 1       -> 0x5a00
        // depop         4 * 0x40               -> 0x5b00
        // voice infos   4 * 0x218              -> 0x6360
        // sort order    4 * 4                  -> 0x6370
        // channels      4 * 0xd0               -> 0x66b0
        // voice states  4 * 0xd8               -> 0x6a10
        // mix infos     0x940                  -> 0x7350
        // effect order  0, mix order 4         -> 0x7354
        // mix graph     node states 4 + 0xc + 2 * 0x40 = 0x90, edge
        //               matrix 0x40: 0xd0      -> 0x7424
        // memory pools  (0x7430) + 16 * 0x20   -> 0x7630
        // splitters     0x20                   -> 0x7650
        // destinations  2 * 0xe0               -> 0x7810
        // DSP states    4 * 0xd8               -> 0x7b70
        // metrics       frame 6 * 0x10 + 100 * 0x10 + 0x18 = 0x6b8,
        //               3 * 0x6b8 + 0xc = 0x1434 -> 0x1500 -> 0x9070
        let parameter = AudioRendererParameter {
            sample_count: 240,
            mix_buffer_count: 6,
            sub_mix_count: 0,
            voice_count: 4,
            sink_count: 1,
            effect_count: 0,
            performance_frame_count: 2,
            splitter_count: 1,
            splitter_destination_count: 2,
            revision: tag(b'V', 2),
            ..AudioRendererParameter::default()
        };
        assert_eq!(unaligned_size(&parameter), 0x9070);
        assert_eq!(work_buffer_size(&parameter), 0xa000);
    }

    /// REV5: the splitter bug fix and version 2 performance metrics.
    #[test]
    fn revision_5_has_the_splitter_bug_fix_and_version_2_metrics() {
        // sample count 160, 6 mix buffers, 2 sub mixes (3 mixes), 8 voices,
        // 1 sink, 2 effects, 1 performance frame, 1 splitter,
        // 2 destinations, 34 memory pools. Running sums:
        // mix buffers   4 * 160 * 12           -> 0x1e00
        // upsampler     4 * 240 * 12 * 3       -> 0xa500
        // depop         4 * 0x40               -> 0xa600
        // voice infos   8 * 0x218              -> 0xb6c0
        // sort order    8 * 4                  -> 0xb6e0
        // channels      8 * 0xd0               -> 0xbd60
        // voice states  8 * 0xd8               -> 0xc420
        // mix infos     3 * 0x940              -> 0xdfe0
        // effect order  2 * 3 * 4              -> 0xdff8
        // mix order     (0xe000) + 3 * 4       -> 0xe00c
        // mix graph     node states 36 + 36 + 2 * 0x40 = 0xc8, edge
        //               matrix 0x40: 0x110     -> 0xe11c
        // memory pools  (0xe120) + 34 * 0x20   -> 0xe560
        // splitters     0x20                   -> 0xe580
        // destinations  2 * 0xe0               -> 0xe740
        // bug fix       2 * 4                  -> 0xe748
        // DSP states    (0xe750) + 8 * 0xd8    -> 0xee10
        // metrics       frame 14 * 0x18 + 100 * 0x18 + 0x30 = 0xae0,
        //               2 * 0xae0 + 0xc = 0x15cc -> 0x1600 -> 0x10410
        let parameter = AudioRendererParameter {
            sample_count: 160,
            mix_buffer_count: 6,
            sub_mix_count: 2,
            voice_count: 8,
            sink_count: 1,
            effect_count: 2,
            performance_frame_count: 1,
            splitter_count: 1,
            splitter_destination_count: 2,
            revision: tag(b'V', 5),
            ..AudioRendererParameter::default()
        };
        assert_eq!(unaligned_size(&parameter), 0x10410);
        assert_eq!(work_buffer_size(&parameter), 0x11000);
    }

    /// REV16 of a Switch 2 program counts as REV15: version 2 splitter
    /// destinations and their biquad filter states.
    #[test]
    fn a_switch_2_revision_has_all_features() {
        // sample count 240, 24 mix buffers, 4 sub mixes (5 mixes),
        // 32 voices, 2 sinks, 4 effects, 1 performance frame, 2 splitters,
        // 4 destinations, 132 memory pools. Running sums:
        // mix buffers   4 * 240 * 30           -> 0x7080
        // upsampler     4 * 240 * 30 * 6       -> 0x31380
        // depop         4 * 0x40               -> 0x31480
        // voice infos   32 * 0x218             -> 0x35780
        // sort order    32 * 4                 -> 0x35800
        // channels      32 * 0xd0              -> 0x37200
        // voice states  32 * 0xd8              -> 0x38d00
        // mix infos     5 * 0x940              -> 0x3bb40
        // effect order  4 * 5 * 4              -> 0x3bb90
        // mix order     5 * 4                  -> 0x3bba4
        // mix graph     node states 100 + 60 + 2 * 0x40 = 0x120, edge
        //               matrix 0x40: 0x160     -> 0x3bd04
        // memory pools  (0x3bd10) + 132 * 0x20 -> 0x3cd90
        // splitters     2 * 0x20               -> 0x3cdd0
        // destinations  4 * 0x128              -> 0x3d270
        // bug fix       4 * 4                  -> 0x3d280
        // filter states 4 * 4 * 0x20           -> 0x3d480
        // DSP states    32 * 0xd8              -> 0x3ef80
        // metrics       frame 44 * 0x18 + 100 * 0x18 + 0x30 = 0xd98,
        //               2 * 0xd98 + 0xc = 0x1b3c -> 0x1c00 -> 0x40b80
        let switch_2 = AudioRendererParameter {
            sample_count: 240,
            mix_buffer_count: 24,
            sub_mix_count: 4,
            voice_count: 32,
            sink_count: 2,
            effect_count: 4,
            performance_frame_count: 1,
            splitter_count: 2,
            splitter_destination_count: 4,
            revision: tag(b'v', 16),
            ..AudioRendererParameter::default()
        };
        assert_eq!(unaligned_size(&switch_2), 0x40b80);
        assert_eq!(work_buffer_size(&switch_2), 0x41000);
        let newest = AudioRendererParameter {
            revision: tag(b'V', 15),
            ..switch_2
        };
        assert_eq!(unaligned_size(&newest), 0x40b80);
    }

    #[test]
    fn revision_tags() {
        assert_eq!(revision_number(tag(b'V', 0)), Some(0));
        assert_eq!(revision_number(tag(b'V', 11)), Some(11));
        assert_eq!(revision_number(tag(b'v', 16)), Some(16));
        assert_eq!(revision_number(u32::from_le_bytes(*b"REV1")), Some(1));
        assert_eq!(revision_number(u32::from_le_bytes(*b"REX1")), None);
        assert_eq!(revision_number(u32::from_le_bytes(*b"rEV1")), None);
        assert_eq!(revision_number(u32::from_le_bytes(*b"RE V")), None);
        assert_eq!(
            revision_number(u32::from_le_bytes([b'R', b'E', b'V', b'0' - 1])),
            None
        );
        assert_eq!(revision_number(0), None);

        // A number above Ryujinx's newest has the features of the newest.
        let newest = AudioRendererParameter {
            sample_count: 240,
            mix_buffer_count: 6,
            sub_mix_count: 1,
            voice_count: 4,
            sink_count: 1,
            effect_count: 1,
            performance_frame_count: 1,
            splitter_count: 1,
            splitter_destination_count: 1,
            revision: tag(b'V', NEWEST_REVISION as u8),
            ..AudioRendererParameter::default()
        };
        for revision in [tag(b'V', 16), tag(b'v', 16), tag(b'v', 40)] {
            let higher = AudioRendererParameter { revision, ..newest };
            assert_eq!(unaligned_size(&higher), unaligned_size(&newest));
        }
        // A bad tag counts as revision 0, which has no splitters.
        let bad = AudioRendererParameter {
            revision: u32::from_le_bytes(*b"REX9"),
            ..newest
        };
        let revision_0 = AudioRendererParameter {
            revision: tag(b'V', 0),
            ..newest
        };
        assert_eq!(unaligned_size(&bad), unaligned_size(&revision_0));
        assert!(unaligned_size(&bad) < unaligned_size(&newest));
    }

    #[test]
    fn huge_counts_do_not_panic() {
        for revision in [tag(b'V', 1), tag(b'V', 5), tag(b'v', 16)] {
            let huge = AudioRendererParameter {
                sample_count: u32::MAX,
                mix_buffer_count: u32::MAX,
                sub_mix_count: u32::MAX,
                voice_count: u32::MAX,
                sink_count: u32::MAX,
                effect_count: u32::MAX,
                performance_frame_count: u32::MAX,
                splitter_count: u32::MAX,
                splitter_destination_count: u32::MAX,
                revision,
                ..AudioRendererParameter::default()
            };
            let size = work_buffer_size(&huge);
            assert_eq!(size % WORK_BUFFER_ALIGNMENT, 0);
            assert!(size > u64::from(u32::MAX));
        }
    }
}

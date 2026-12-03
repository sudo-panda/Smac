// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// The work buffer sizes, and the checks of the decoder parameters with
// their order and their Result codes, are ported from Ryujinx
// (https://git.ryujinx.app/projects/Ryubing.git:
// src/Ryujinx.Horizon/Sdk/Codec/Detail/HardwareOpusDecoderManager.cs and
// src/Ryujinx.Horizon/Sdk/Codec/CodecResult.cs), under its license:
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

//! The hardware Opus decoder service, "hwopus" (IHardwareOpusDecoderManager
//! on the Switchbrew Audio_services page), and the decoders that it gives
//! (IHardwareOpusDecoder).
//!
//! Smac plays no sound, so a decoder decodes nothing. It writes silence:
//! zero s16 samples, as many as a real decoder writes for the packet. The
//! packet itself gives that count: the TOC byte and the frame count of
//! RFC 6716 (sections 3.1 and 3.2), and, for each stream of a multistream
//! packet before the last, the self-delimiting framing of RFC 6716
//! Appendix B. The decoder gives the consumed size, the sample count and
//! the errors of a real decoder.
//!
//! The decoders use no work buffer.

use std::fmt::Display;

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// The module of the hwopus Result codes (Eden result.h, ErrorModule
/// HwOpus; Ryujinx CodecResult.cs).
const MODULE: u32 = 111;

const fn result(description: u32) -> u32 {
    (description << 9) | MODULE
}

/// libopus OPUS_BAD_ARG: a channel mapping that libopus rejects (Eden
/// errors.h, ResultLibOpusBadArg, and hardware_opus.cpp, which maps the
/// libopus errors to Result codes).
const RESULT_BAD_ARG: u32 = result(2);

/// The packet does not fit in the input buffer or in the input part of the
/// work buffer, or its samples do not fit in the output buffer (Eden
/// errors.h, ResultBufferTooSmall; Ryujinx CodecResult.cs, InvalidLength).
const RESULT_BUFFER_TOO_SMALL: u32 = result(3);

/// The input is not longer than the packet header (Eden errors.h,
/// ResultInputDataTooSmall, and decoder.cpp). Ryujinx gives InvalidLength
/// (3) for input shorter than the header.
const RESULT_INPUT_DATA_TOO_SMALL: u32 = result(8);

/// libopus OPUS_INVALID_PACKET (Eden errors.h, ResultLibOpusInvalidPacket).
/// Ryujinx gives 133 (CodecResult.cs, OpusInvalidPacket).
const RESULT_INVALID_PACKET: u32 = result(17);

/// The Result codes of bad decoder parameters (Ryujinx CodecResult.cs;
/// Eden errors.h has the same 1001 and 1002).
const RESULT_INVALID_NUMBER_OF_STREAMS: u32 = result(1000);
const RESULT_INVALID_SAMPLE_RATE: u32 = result(1001);
const RESULT_INVALID_CHANNEL_COUNT: u32 = result(1002);

/// The size of the header in front of each packet: a big-endian u32 size
/// of the packet and a big-endian u32 final range of the encoder (libnx
/// hwopus.h, HwopusHeader; Eden parameters.h, OpusPacketHeader).
const PACKET_HEADER_SIZE: usize = 8;

/// The input part of the work buffer of a decoder that is not
/// multistream: the largest packet that it takes (Eden decoder.cpp,
/// in_data; the 1536 bytes of the work buffer size of Ryujinx).
const SINGLE_STREAM_INPUT_SIZE: u32 = 0x600;

/// The bytes of the input part of the work buffer of a multistream
/// decoder for each stream, before the alignment to 64 bytes (Eden
/// decoder.cpp, in_data; Ryujinx GetWorkBufferSizeForMultiStream).
const MULTISTREAM_INPUT_SIZE_PER_STREAM: u32 = 1500;

/// The longest packet, 120 ms, in units of 2.5 ms (RFC 6716 section
/// 3.2.5, R5).
const MAX_PACKET_DURATION: u32 = 48;

/// The longest frame that a frame length can code, and the longest frame
/// that libopus takes without one (RFC 6716 section 3.2.1).
const MAX_FRAME_LENGTH: usize = 1275;

/// The sizes of the parameter structures (Ryujinx
/// HardwareOpusMultiStreamDecoderParameterInternal(Ex).cs; Eden
/// parameters.h).
const MULTISTREAM_PARAMETER_SIZE: usize = 0x110;
const MULTISTREAM_PARAMETER_EX_SIZE: usize = 0x118;

/// The flag of the Ex parameters for a large frame size (Ryujinx
/// OpusDecoderFlags.cs, LargeFrameSize).
const FLAG_LARGE_FRAME_SIZE: i32 = 1;

fn unsupported(service: &str, command: &str, what: impl Display) -> Error {
    Error::Unsupported(format!("{service} {command} with {what}"))
}

/// The name of command `id` in `commands`.
fn command_name<S>(commands: &[Command<S>], id: u32) -> &'static str {
    commands
        .iter()
        .find(|command| command.id == id)
        .map_or("(unknown command)", |command| command.name)
}

/// The little-endian s32 at `offset` of `bytes`.
fn s32(bytes: &[u8], offset: usize) -> Option<i32> {
    let bytes = bytes.get(offset..offset.checked_add(4)?)?;
    Some(i32::from_le_bytes(bytes.try_into().ok()?))
}

fn align_up(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}

/// The parameters of a decoder, as the client gives them (Ryujinx
/// HardwareOpus*DecoderParameterInternal*.cs; Eden parameters.h). The
/// values are s32, as in Ryujinx and libnx.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Parameters {
    sample_rate: i32,
    channels: i32,
    /// The stream count and the stereo stream count of a multistream
    /// decoder, or `None`.
    streams: Option<(i32, i32)>,
    large_frame_size: bool,
}

impl Parameters {
    /// HardwareOpusDecoderParameterInternal at the start of `data` (8
    /// bytes: the sample rate and the channel count), or with `ex`
    /// HardwareOpusDecoderParameterInternalEx (0x10 bytes: the same, a
    /// u32 of flags and a reserved u32).
    fn single(command: &str, data: &[u8], ex: bool) -> Result<Parameters, Error> {
        let parse = || {
            Some(Parameters {
                sample_rate: s32(data, 0)?,
                channels: s32(data, 4)?,
                streams: None,
                large_frame_size: ex && (s32(data, 8)? & FLAG_LARGE_FRAME_SIZE) != 0,
            })
        };
        parse().ok_or_else(|| {
            unsupported(
                "hwopus",
                command,
                format_args!("{} bytes of input", data.len()),
            )
        })
    }

    /// HardwareOpusMultiStreamDecoderParameterInternal (0x110 bytes: the
    /// sample rate, the channel count, the stream count, the stereo stream
    /// count, and the 256 bytes of the channel mapping), or with `ex`
    /// HardwareOpusMultiStreamDecoderParameterInternalEx (0x118 bytes: a
    /// u32 of flags and a reserved u32 before the mapping), in the first
    /// pointer buffer (Ryujinx; libnx hwopus.c). Gives the parameters and
    /// the mapping.
    fn multistream(
        command: &str,
        context: &mut dyn Context,
        request: &Request,
        ex: bool,
    ) -> Result<(Parameters, Vec<u8>), Error> {
        let size = if ex {
            MULTISTREAM_PARAMETER_EX_SIZE
        } else {
            MULTISTREAM_PARAMETER_SIZE
        };
        let buffer = request
            .pointers
            .first()
            .filter(|buffer| buffer.size >= size as u64)
            .ok_or_else(|| {
                unsupported(
                    "hwopus",
                    command,
                    format_args!(
                        "the pointer buffers {:x?}, not one of {size:#x} bytes",
                        request.pointers
                    ),
                )
            })?;
        let mut bytes = vec![0; size];
        context.read(buffer.address, &mut bytes)?;
        let mapping_offset = if ex { 0x18 } else { 0x10 };
        let parse = || {
            Some(Parameters {
                sample_rate: s32(&bytes, 0)?,
                channels: s32(&bytes, 4)?,
                streams: Some((s32(&bytes, 8)?, s32(&bytes, 0xc)?)),
                large_frame_size: ex && (s32(&bytes, 0x10)? & FLAG_LARGE_FRAME_SIZE) != 0,
            })
        };
        let parameters =
            parse().ok_or_else(|| unsupported("hwopus", command, "a short parameter structure"))?;
        let mapping = bytes.get(mapping_offset..).unwrap_or_default().to_vec();
        Ok((parameters, mapping))
    }

    /// 8, 12, 16, 24 or 48 kHz (Ryujinx IsValidSampleRate; Eden
    /// decoder_manager.cpp).
    fn valid_sample_rate(&self) -> bool {
        matches!(self.sample_rate, 8000 | 12000 | 16000 | 24000 | 48000)
    }

    /// One or two channels (Ryujinx IsValidChannelCount).
    fn valid_channel_count(&self) -> bool {
        matches!(self.channels, 1..=2)
    }

    /// 1 to 255 channels (Ryujinx IsValidMultiChannelCount; Eden
    /// OpusStreamCountMax).
    fn valid_multistream_channel_count(&self) -> bool {
        matches!(self.channels, 1..=255)
    }

    /// At least one stream, no more stereo streams than streams, and no
    /// more streams and stereo streams together than channels (Ryujinx
    /// IsValidNumberOfStreams). The sum does not wrap, as it can in
    /// Ryujinx.
    fn valid_streams(&self) -> bool {
        let Some((streams, stereo)) = self.streams else {
            return false;
        };
        streams > 0
            && stereo >= 0
            && stereo <= streams
            && i64::from(streams) + i64::from(stereo) <= i64::from(self.channels)
    }

    /// The checked parameters, as u32: the sample rate, the channel count,
    /// and the stream and stereo stream counts (1 and 0 for a decoder that
    /// is not multistream).
    fn checked(&self) -> (u32, u32, u32, u32) {
        let unsigned = |value: i32| u32::try_from(value).unwrap_or_default();
        let (streams, stereo) = self.streams.unwrap_or((1, 0));
        (
            unsigned(self.sample_rate),
            unsigned(self.channels),
            unsigned(streams),
            unsigned(stereo),
        )
    }

    /// The output part of the work buffer (Ryujinx): the channel count
    /// times 1920, or 5760 with the large frame size flag, divided by the
    /// ratio of 48 kHz to the sample rate, aligned to 64.
    fn frame_size(&self) -> u32 {
        let (sample_rate, channels, _, _) = self.checked();
        let frame = if self.large_frame_size { 5760 } else { 1920 };
        align_up(channels * frame / (48000 / sample_rate), 64)
    }
}

/// The first Result code of `checks` whose condition is false.
fn first_failure(checks: &[(bool, u32)]) -> Option<u32> {
    checks
        .iter()
        .find(|(valid, _)| !valid)
        .map(|&(_, result)| result)
}

/// The size of the libopus decoder of the console in the work buffer, for
/// one or two channels (Ryujinx GetOpusDecoderSize).
fn opus_decoder_size(channels: u32) -> u32 {
    const SILK_DECODER_SIZE: u32 = 0x2160;
    let opus_decoder_size = opus_decoder_alloc_size(channels) | 0x50;
    opus_decoder_size + SILK_DECODER_SIZE + celt_decoder_size(channels)
}

/// Ryujinx GetOpusDecoderAllocSize.
fn opus_decoder_alloc_size(channels: u32) -> u32 {
    channels * 0x800 + 0x4800
}

/// Ryujinx GetCeltDecoderSize.
fn celt_decoder_size(channels: u32) -> u32 {
    const DECODE_BUFFER_SIZE: u32 = 0x2030;
    const OVERLAP: u32 = 120;
    const EBANDS_COUNT: u32 = 21;
    (DECODE_BUFFER_SIZE + OVERLAP * 4) * channels + EBANDS_COUNT * 16 + 0x54
}

/// The size of the libopus multistream decoder of the console in the work
/// buffer, for checked stream counts (Ryujinx
/// GetOpusMultistreamDecoderSize).
fn opus_multistream_decoder_size(streams: u32, stereo_streams: u32) -> u32 {
    let mono = align_up(opus_decoder_size(1) - opus_decoder_alloc_size(1), 4);
    let stereo = align_up(opus_decoder_size(2) - opus_decoder_alloc_size(2), 4);
    mono * (streams - stereo_streams) + stereo * stereo_streams + 0xb920
}

/// The work buffer size of a decoder with checked `parameters`: the
/// decoder, the input part and the output part (Ryujinx GetWorkBufferSize
/// and GetWorkBufferSizeForMultiStream and their Ex forms). With `dsp`,
/// for the ExEx commands, the decoder part is 0, as in Ryujinx
/// (GetDspOpusDecoderSize), which does not know its size.
fn work_buffer_size(parameters: &Parameters, dsp: bool) -> u32 {
    let (_, channels, streams, stereo_streams) = parameters.checked();
    let (decoder, input) = if parameters.streams.is_some() {
        (
            opus_multistream_decoder_size(streams, stereo_streams),
            align_up(streams * MULTISTREAM_INPUT_SIZE_PER_STREAM, 64),
        )
    } else {
        (opus_decoder_size(channels), SINGLE_STREAM_INPUT_SIZE)
    };
    let decoder = if dsp { 0 } else { decoder };
    decoder + input + parameters.frame_size()
}

/// The reply of a GetWorkBufferSize command: the first failure of
/// `checks`, or the u32 size of the work buffer.
fn work_buffer_size_reply(
    context: &mut dyn Context,
    command: &str,
    parameters: &Parameters,
    checks: &[(bool, u32)],
    dsp: bool,
) -> Reply {
    if let Some(result) = first_failure(checks) {
        return Reply::with_result(result);
    }
    if dsp {
        context.warn(format!(
            "hwopus {command}: the size of the DSP decoder in the work buffer has no public \
             source; Smac counts 0 bytes for it, as Ryujinx does"
        ));
    }
    Reply {
        data: work_buffer_size(parameters, dsp).to_le_bytes().to_vec(),
        ..Reply::default()
    }
}

/// hwopus (IHardwareOpusDecoderManager).
#[derive(Default)]
pub struct HardwareOpusDecoderManager;

impl HardwareOpusDecoderManager {
    fn name(request: &Request) -> &'static str {
        command_name(Self::COMMANDS, request.command)
    }

    /// Checks the work buffer of an Open command: the u32 size at `offset`
    /// of the input and one copy handle of transfer memory (Ryujinx; Eden
    /// hardware_opus_decoder_manager.cpp; libnx hwopus.c). The decoders of
    /// Smac do not use it.
    fn check_work_buffer(
        context: &mut dyn Context,
        request: &Request,
        offset: usize,
    ) -> Result<(), Error> {
        let command = Self::name(request);
        if s32(&request.data, offset).is_none() {
            return Err(unsupported(
                "hwopus",
                command,
                format_args!("{} bytes of input", request.data.len()),
            ));
        }
        match request.copy_handles.as_slice() {
            [handle] if context.transfer_memory(*handle).is_some() => Ok(()),
            handles => Err(unsupported(
                "hwopus",
                command,
                format_args!("copy handles {handles:x?}, not one of transfer memory"),
            )),
        }
    }

    /// Opens a decoder with `parameters`, if they pass `checks`. A
    /// multistream decoder also needs a `mapping` that libopus takes: each
    /// channel maps to a decoded channel or to 255, silence
    /// (opus_multistream_decoder_init); else Eden gives OPUS_BAD_ARG.
    fn open(
        context: &mut dyn Context,
        parameters: &Parameters,
        checks: &[(bool, u32)],
        mapping: &[u8],
    ) -> Reply {
        if let Some(result) = first_failure(checks) {
            return Reply::with_result(result);
        }
        let (_, channels, streams, stereo_streams) = parameters.checked();
        if parameters.streams.is_some() {
            let decoded_channels = streams + stereo_streams;
            let valid = mapping
                .iter()
                .take(channels as usize)
                .all(|&channel| u32::from(channel) < decoded_channels || channel == 255);
            if !valid {
                return Reply::with_result(RESULT_BAD_ARG);
            }
        }
        context.output_object(Box::new(HardwareOpusDecoder::new(parameters)));
        Reply::with_result(RESULT_SUCCESS)
    }

    /// OpenHardwareOpusDecoder (0) and OpenHardwareOpusDecoderEx (4,
    /// [12.0.0+]): take the parameters, the u32 size of the work buffer
    /// after them, and a copy handle of the transfer memory of the work
    /// buffer. Give an IHardwareOpusDecoder. Command 0 checks the sample
    /// rate first, and command 4 the channel count first (Ryujinx).
    fn open_hardware_opus_decoder(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let ex = request.command == 4;
        let parameters = Parameters::single(Self::name(request), &request.data, ex)?;
        Self::check_work_buffer(context, request, if ex { 0x10 } else { 8 })?;
        let rate = (parameters.valid_sample_rate(), RESULT_INVALID_SAMPLE_RATE);
        let channels = (
            parameters.valid_channel_count(),
            RESULT_INVALID_CHANNEL_COUNT,
        );
        let checks = if ex {
            [channels, rate]
        } else {
            [rate, channels]
        };
        Ok(Self::open(context, &parameters, &checks, &[]))
    }

    /// OpenHardwareOpusDecoderForMultiStream (2, [3.0.0+]) and
    /// OpenHardwareOpusDecoderForMultiStreamEx (6, [12.0.0+]): take the
    /// u32 size of the work buffer, the parameters in a pointer buffer,
    /// and a copy handle of the transfer memory of the work buffer. Give
    /// an IHardwareOpusDecoder.
    fn open_hardware_opus_decoder_for_multistream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let ex = request.command == 6;
        let (parameters, mapping) =
            Parameters::multistream(Self::name(request), context, request, ex)?;
        Self::check_work_buffer(context, request, 0)?;
        let checks = [
            (parameters.valid_sample_rate(), RESULT_INVALID_SAMPLE_RATE),
            (
                parameters.valid_multistream_channel_count(),
                RESULT_INVALID_CHANNEL_COUNT,
            ),
            (parameters.valid_streams(), RESULT_INVALID_NUMBER_OF_STREAMS),
        ];
        Ok(Self::open(context, &parameters, &checks, &mapping))
    }

    /// GetWorkBufferSize (1), GetWorkBufferSizeEx (5, [12.0.0+]) and
    /// GetWorkBufferSizeExEx (8, [16.0.0+]): take the parameters and give
    /// the u32 size of the work buffer.
    fn get_work_buffer_size(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let command = Self::name(request);
        let parameters = Parameters::single(command, &request.data, request.command != 1)?;
        let checks = [
            (
                parameters.valid_channel_count(),
                RESULT_INVALID_CHANNEL_COUNT,
            ),
            (parameters.valid_sample_rate(), RESULT_INVALID_SAMPLE_RATE),
        ];
        let dsp = request.command == 8;
        Ok(work_buffer_size_reply(
            context,
            command,
            &parameters,
            &checks,
            dsp,
        ))
    }

    /// GetWorkBufferSizeForMultiStream (3, [3.0.0+]),
    /// GetWorkBufferSizeForMultiStreamEx (7, [12.0.0+]) and
    /// GetWorkBufferSizeForMultiStreamExEx (9, [16.0.0+]): take the
    /// parameters in a pointer buffer and give the u32 size of the work
    /// buffer. Bad stream counts give InvalidSampleRate here, in Ryujinx
    /// and in Eden (decoder_manager.cpp).
    fn get_work_buffer_size_for_multistream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let command = Self::name(request);
        let (parameters, _) =
            Parameters::multistream(command, context, request, request.command != 3)?;
        let checks = [
            (
                parameters.valid_multistream_channel_count(),
                RESULT_INVALID_CHANNEL_COUNT,
            ),
            (parameters.valid_sample_rate(), RESULT_INVALID_SAMPLE_RATE),
            (parameters.valid_streams(), RESULT_INVALID_SAMPLE_RATE),
        ];
        let dsp = request.command == 9;
        Ok(work_buffer_size_reply(
            context,
            command,
            &parameters,
            &checks,
            dsp,
        ))
    }
}

impl Service for HardwareOpusDecoderManager {
    const NAME: &'static str = "hwopus";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "OpenHardwareOpusDecoder",
            handler: HardwareOpusDecoderManager::open_hardware_opus_decoder,
        },
        Command {
            id: 1,
            name: "GetWorkBufferSize",
            handler: HardwareOpusDecoderManager::get_work_buffer_size,
        },
        Command {
            id: 2,
            name: "OpenHardwareOpusDecoderForMultiStream",
            handler: HardwareOpusDecoderManager::open_hardware_opus_decoder_for_multistream,
        },
        Command {
            id: 3,
            name: "GetWorkBufferSizeForMultiStream",
            handler: HardwareOpusDecoderManager::get_work_buffer_size_for_multistream,
        },
        Command {
            id: 4,
            name: "OpenHardwareOpusDecoderEx",
            handler: HardwareOpusDecoderManager::open_hardware_opus_decoder,
        },
        Command {
            id: 5,
            name: "GetWorkBufferSizeEx",
            handler: HardwareOpusDecoderManager::get_work_buffer_size,
        },
        Command {
            id: 6,
            name: "OpenHardwareOpusDecoderForMultiStreamEx",
            handler: HardwareOpusDecoderManager::open_hardware_opus_decoder_for_multistream,
        },
        Command {
            id: 7,
            name: "GetWorkBufferSizeForMultiStreamEx",
            handler: HardwareOpusDecoderManager::get_work_buffer_size_for_multistream,
        },
        Command {
            id: 8,
            name: "GetWorkBufferSizeExEx",
            handler: HardwareOpusDecoderManager::get_work_buffer_size,
        },
        Command {
            id: 9,
            name: "GetWorkBufferSizeForMultiStreamExEx",
            handler: HardwareOpusDecoderManager::get_work_buffer_size_for_multistream,
        },
    ];
}

/// The duration of each frame of a packet with the TOC byte `toc`, in
/// units of 2.5 ms: the configuration number in the top 5 bits of the TOC
/// byte selects it (RFC 6716 section 3.1, Table 2).
fn frame_duration(toc: u8) -> u32 {
    let config = toc >> 3;
    match config {
        // SILK-only, NB, MB and WB: 10, 20, 40 and 60 ms.
        0..=11 => [4, 8, 16, 24][usize::from(config % 4)],
        // Hybrid, SWB and FB: 10 and 20 ms.
        12..=15 => [4, 8][usize::from(config % 2)],
        // CELT-only, NB, WB, SWB and FB: 2.5, 5, 10 and 20 ms.
        _ => [1, 2, 4, 8][usize::from(config % 4)],
    }
}

/// A reader of the bytes of a packet.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, position: 0 }
    }

    fn byte(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.position)?;
        self.position += 1;
        Some(byte)
    }

    /// A frame length: one byte below 252, or two bytes, the first plus
    /// four times the second (RFC 6716 section 3.2.1).
    fn length(&mut self) -> Option<usize> {
        let first = self.byte()?;
        if first < 252 {
            return Some(usize::from(first));
        }
        let second = self.byte()?;
        Some(usize::from(first) + 4 * usize::from(second))
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }
}

/// An Opus packet of one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stream {
    toc: u8,
    /// The number of frames.
    count: u32,
    /// The length of the packet in bytes, with its padding.
    length: usize,
}

/// The Opus packet of one stream at the start of `data`, or `None` if it
/// breaks a rule of RFC 6716 section 3.2 (R1 to R7). With
/// `self_delimited` the packet has the framing of RFC 6716 Appendix B: the
/// length of its last frame (of each frame, for code 1 and CBR code 3)
/// comes before the frame data, and bytes of other packets can follow it.
/// Without it the packet takes all of `data`, and its last frame (each
/// frame, for CBR) is at most 1275 bytes, as libopus requires.
fn parse_stream(data: &[u8], self_delimited: bool) -> Option<Stream> {
    let mut header = Reader::new(data);
    let toc = header.byte()?;
    // The frame count code in the low 2 bits of the TOC byte (section
    // 3.2): one frame, two frames of equal size, two frames of different
    // sizes, or a frame count byte (section 3.2.5).
    let (count, vbr, padding) = match toc & 3 {
        0 => (1, false, 0),
        1 => (2, false, 0),
        2 => (2, true, 0),
        _ => {
            let frame_count = header.byte()?;
            let count = u32::from(frame_count & 0x3f);
            if count == 0 || count * frame_duration(toc) > MAX_PACKET_DURATION {
                return None;
            }
            // The padding length: each byte of 255 adds 254 bytes and
            // another length byte.
            let mut padding = 0;
            if frame_count & 0x40 != 0 {
                loop {
                    let byte = header.byte()?;
                    padding += if byte == 255 { 254 } else { usize::from(byte) };
                    if byte != 255 {
                        break;
                    }
                }
            }
            (count, frame_count & 0x80 != 0, padding)
        }
    };
    // The frame lengths and the frames, before the padding at the end.
    let end = data.len().checked_sub(padding)?;
    let mut body = Reader::new(data.get(header.position..end)?);
    let mut coded = 0;
    if vbr {
        for _ in 1..count {
            coded += body.length()?;
        }
    }
    let frames = if self_delimited {
        let length = body.length()?;
        if vbr {
            coded + length
        } else {
            length * count as usize
        }
    } else {
        // The last frame (each frame, for CBR) takes the rest.
        let rest = body.remaining().checked_sub(coded)?;
        let last = if vbr {
            rest
        } else if rest % count as usize == 0 {
            rest / count as usize
        } else {
            return None;
        };
        if last > MAX_FRAME_LENGTH {
            return None;
        }
        body.remaining()
    };
    if frames > body.remaining() {
        return None;
    }
    Some(Stream {
        toc,
        count,
        length: header.position + body.position + frames + padding,
    })
}

/// The samples for each channel at `sample_rate` of `packet`, a packet of
/// `streams` Opus streams: each stream but the last has the
/// self-delimiting framing (RFC 6716 Appendix B; RFC 7845 section 5.1.1).
/// The streams must have the same duration, as libopus requires
/// (opus_multistream_decode). `None` for an invalid packet.
fn packet_samples(packet: &[u8], streams: u32, sample_rate: u32) -> Option<u32> {
    let mut rest = packet;
    let mut samples = None;
    for stream in 0..streams {
        let parsed = parse_stream(rest, stream + 1 != streams)?;
        let stream_samples = parsed.count * frame_duration(parsed.toc) * (sample_rate / 400);
        if samples.is_some_and(|samples| samples != stream_samples) {
            return None;
        }
        samples = Some(stream_samples);
        rest = rest.get(parsed.length..)?;
    }
    samples
}

/// What a decode gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Decoded {
    /// The bytes of the input that the decoder used: the header and the
    /// packet.
    consumed: u32,
    /// The samples for each channel.
    samples: u32,
}

/// Why a decode gives no samples.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DecodeError {
    /// The Result code of the decoder.
    Result(u32),
    /// An empty packet. libopus conceals a lost packet for it, with a
    /// sample count from the output size that the console gives libopus,
    /// which has no public source.
    EmptyPacket,
}

/// IHardwareOpusDecoder: a decoder that writes silence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareOpusDecoder {
    sample_rate: u32,
    channels: u32,
    /// The streams of each packet: 1 for a decoder that is not
    /// multistream.
    streams: u32,
    /// The size of the input part of the work buffer: the largest packet.
    max_packet_size: u32,
}

impl HardwareOpusDecoder {
    fn new(parameters: &Parameters) -> HardwareOpusDecoder {
        let (sample_rate, channels, streams, _) = parameters.checked();
        let max_packet_size = if parameters.streams.is_some() {
            align_up(streams * MULTISTREAM_INPUT_SIZE_PER_STREAM, 64)
        } else {
            SINGLE_STREAM_INPUT_SIZE
        };
        HardwareOpusDecoder {
            sample_rate,
            channels,
            streams,
            max_packet_size,
        }
    }

    /// Decodes the packet of `input`, the first bytes of the input buffer,
    /// into an output buffer of `output_size` bytes. The checks are those
    /// of Eden (decoder.cpp) and Ryujinx (HardwareOpusDecoder.cs,
    /// DecodeInterleaved), in their order: the input is longer than the
    /// header; the packet fits in the input and in the input part of the
    /// work buffer; the packet is valid; its samples fit in the output.
    fn decode_packet(&self, input: &[u8], output_size: u64) -> Result<Decoded, DecodeError> {
        let header = input
            .first_chunk::<4>()
            .filter(|_| input.len() > PACKET_HEADER_SIZE)
            .ok_or(DecodeError::Result(RESULT_INPUT_DATA_TOO_SMALL))?;
        let size = u32::from_be_bytes(*header);
        let packet = input
            .get(PACKET_HEADER_SIZE..)
            .and_then(|packet| packet.get(..size as usize))
            .filter(|_| size <= self.max_packet_size)
            .ok_or(DecodeError::Result(RESULT_BUFFER_TOO_SMALL))?;
        if packet.is_empty() {
            return Err(DecodeError::EmptyPacket);
        }
        let samples = packet_samples(packet, self.streams, self.sample_rate)
            .ok_or(DecodeError::Result(RESULT_INVALID_PACKET))?;
        if u64::from(samples) * u64::from(self.channels) * 2 > output_size {
            return Err(DecodeError::Result(RESULT_BUFFER_TOO_SMALL));
        }
        Ok(Decoded {
            consumed: size + PACKET_HEADER_SIZE as u32,
            samples,
        })
    }

    /// The decode commands: DecodeInterleavedOld (0),
    /// DecodeInterleavedForMultiStreamOld (2, [3.0.0+]),
    /// DecodeInterleavedWithPerfOld (4, [4.0.0+]),
    /// DecodeInterleavedForMultiStreamWithPerfOld (5, [4.0.0+]),
    /// DecodeInterleavedWithPerfAndResetOld (6, [6.0.0+]),
    /// DecodeInterleavedForMultiStreamWithPerfAndResetOld (7, [6.0.0+]),
    /// DecodeInterleaved (8, [7.0.0+]) and
    /// DecodeInterleavedForMultiStream (9, [7.0.0+]). Each takes the
    /// packet header and the packet in a map alias send buffer, and gives
    /// the s16 samples, interleaved, in a map alias receive buffer
    /// (Ryujinx; Eden hardware_opus_decoder.cpp; libnx hwopus.c).
    /// Commands 6 to 9 also take a bool that resets the decoder: the
    /// decoder keeps no state, so it changes nothing. The output is the
    /// u32 consumed size and the u32 sample count for each channel, and
    /// for commands 4 to 9 a u64 time of the decode, 0 as in Ryujinx. The
    /// decoder decodes the packets of its own kind, whatever the command,
    /// as in Ryujinx.
    fn decode(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let command = command_name(Self::COMMANDS, request.command);
        let (Some(input), Some(output)) = (request.sends.first(), request.receives.first()) else {
            return Err(unsupported(
                "IHardwareOpusDecoder",
                command,
                format_args!(
                    "send buffers {:x?} and receive buffers {:x?}",
                    request.sends, request.receives
                ),
            ));
        };
        // A valid packet is in the first bytes, the header and the input
        // part of the work buffer.
        let limit = PACKET_HEADER_SIZE as u64 + u64::from(self.max_packet_size);
        let mut bytes = vec![0; input.size.min(limit) as usize];
        context.read(input.address, &mut bytes)?;
        let decoded = match self.decode_packet(&bytes, output.size) {
            Ok(decoded) => decoded,
            Err(DecodeError::Result(result)) => return Ok(Reply::with_result(result)),
            Err(DecodeError::EmptyPacket) => {
                return Err(unsupported(
                    "IHardwareOpusDecoder",
                    command,
                    "an empty Opus packet: libopus conceals a lost packet, and the length of \
                     its output on the console has no public source",
                ));
            }
        };
        let silence = decoded.samples as usize * self.channels as usize * 2;
        context.write(output.address, &vec![0; silence])?;
        let mut data = Vec::with_capacity(16);
        data.extend_from_slice(&decoded.consumed.to_le_bytes());
        data.extend_from_slice(&decoded.samples.to_le_bytes());
        if request.command >= 4 {
            data.extend_from_slice(&0_u64.to_le_bytes());
        }
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// SetContext (1) and SetContextForMultiStream (3, [3.0.0+]): take a
    /// decoder context in a map alias send buffer (Eden
    /// hardware_opus_decoder.cpp). The decoder keeps no state, so it gives
    /// success, as Ryujinx and Eden do.
    fn set_context(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for HardwareOpusDecoder {
    const NAME: &'static str = "IHardwareOpusDecoder";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "DecodeInterleavedOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 1,
            name: "SetContext",
            handler: HardwareOpusDecoder::set_context,
        },
        Command {
            id: 2,
            name: "DecodeInterleavedForMultiStreamOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 3,
            name: "SetContextForMultiStream",
            handler: HardwareOpusDecoder::set_context,
        },
        Command {
            id: 4,
            name: "DecodeInterleavedWithPerfOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 5,
            name: "DecodeInterleavedForMultiStreamWithPerfOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 6,
            name: "DecodeInterleavedWithPerfAndResetOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 7,
            name: "DecodeInterleavedForMultiStreamWithPerfAndResetOld",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 8,
            name: "DecodeInterleaved",
            handler: HardwareOpusDecoder::decode,
        },
        Command {
            id: 9,
            name: "DecodeInterleavedForMultiStream",
            handler: HardwareOpusDecoder::decode,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    const INPUT: u64 = 0x1000;
    const OUTPUT: u64 = 0x10_0000;
    const PARAMETERS: u64 = 0x20_0000;
    const WORK_BUFFER: u32 = 0x40;

    /// A TOC byte: the configuration, the stereo flag and the frame count
    /// code (RFC 6716 section 3.1).
    fn toc(config: u8, stereo: bool, code: u8) -> u8 {
        (config << 3) | (u8::from(stereo) << 2) | code
    }

    /// CELT-only FB, 20 ms frames, and 10 ms frames (RFC 6716 Table 2).
    const CELT_20_MS: u8 = 31;
    const CELT_10_MS: u8 = 30;
    /// SILK-only WB, 60 ms frames.
    const SILK_60_MS: u8 = 11;

    /// `packet` after its header: the big-endian size and a final range.
    fn framed(packet: &[u8]) -> Vec<u8> {
        let mut input = (packet.len() as u32).to_be_bytes().to_vec();
        input.extend_from_slice(&0x1234_5678_u32.to_be_bytes());
        input.extend_from_slice(packet);
        input
    }

    fn single(sample_rate: i32, channels: i32) -> Parameters {
        Parameters {
            sample_rate,
            channels,
            streams: None,
            large_frame_size: false,
        }
    }

    fn multistream(sample_rate: i32, channels: i32, streams: i32, stereo: i32) -> Parameters {
        Parameters {
            sample_rate,
            channels,
            streams: Some((streams, stereo)),
            large_frame_size: false,
        }
    }

    /// Decodes `input` with `decoder` through `command`, into an output
    /// buffer of `output_size` bytes of 0xaa. Gives the reply and the
    /// output buffer.
    fn decode(
        decoder: &mut HardwareOpusDecoder,
        command: u32,
        input: &[u8],
        output_size: usize,
    ) -> (Result<Reply, Error>, Vec<u8>) {
        let mut context = TestContext::with_region(INPUT, input.to_vec());
        context.regions.push((OUTPUT, vec![0xaa; output_size]));
        let request = Request {
            message_type: 4,
            command,
            data: vec![u8::from(command >= 6)],
            sends: vec![Buffer {
                address: INPUT,
                size: input.len() as u64,
            }],
            receives: vec![Buffer {
                address: OUTPUT,
                size: output_size as u64,
            }],
            ..Request::default()
        };
        let reply = Session::invoke(decoder, &mut context, &request);
        (reply, context.regions.remove(1).1)
    }

    fn output(consumed: usize, samples: u32, perf: bool) -> Vec<u8> {
        let mut data = (consumed as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&samples.to_le_bytes());
        if perf {
            data.extend_from_slice(&0_u64.to_le_bytes());
        }
        data
    }

    #[test]
    fn frame_durations_follow_the_configurations() {
        // 10, 20, 40 and 60 ms of SILK NB; 10 and 20 ms of Hybrid SWB and
        // FB; 2.5 and 20 ms of CELT NB and FB.
        let durations = [
            (0, 4),
            (1, 8),
            (2, 16),
            (3, 24),
            (11, 24),
            (12, 4),
            (13, 8),
            (15, 8),
            (16, 1),
            (19, 8),
            (28, 1),
            (31, 8),
        ];
        for (config, duration) in durations {
            assert_eq!(frame_duration(toc(config, false, 0)), duration, "{config}");
        }
    }

    /// A code 0 packet of one 20 ms frame gives 960 samples at 48 kHz, as
    /// zeros for 2 channels, with each output layout.
    #[test]
    fn a_20_ms_packet_gives_960_samples_for_each_channel() {
        let packet = [toc(CELT_20_MS, true, 0), 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let input = framed(&packet);
        for command in [0, 4, 6, 8] {
            let mut decoder = HardwareOpusDecoder::new(&single(48000, 2));
            let (reply, out) = decode(&mut decoder, command, &input, 0x1000);
            let reply = reply.unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            assert_eq!(reply.data, output(input.len(), 960, command >= 4));
            assert!(out[..960 * 2 * 2].iter().all(|&byte| byte == 0));
            assert!(out[960 * 2 * 2..].iter().all(|&byte| byte == 0xaa));
        }
    }

    /// A code 3 packet of three 10 ms frames gives 30 ms: 720 samples at
    /// 24 kHz. The frames are CBR, or VBR with padding.
    #[test]
    fn a_code_3_packet_of_three_10_ms_frames_gives_720_samples_at_24_khz() {
        let cbr = [&[toc(CELT_10_MS, false, 3), 3][..], &[7; 15]].concat();
        // VBR and padding: lengths 5 and 2, the last frame 4 bytes, and 2
        // bytes of padding.
        let vbr = [
            &[toc(CELT_10_MS, false, 3), 0xc3, 2, 5, 2][..],
            &[7; 5 + 2 + 4 + 2],
        ]
        .concat();
        for packet in [cbr, vbr] {
            let mut decoder = HardwareOpusDecoder::new(&single(24000, 1));
            let input = framed(&packet);
            let (reply, out) = decode(&mut decoder, 8, &input, 720 * 2);
            assert_eq!(reply.unwrap().data, output(input.len(), 720, true));
            assert!(out.iter().all(|&byte| byte == 0));
        }
    }

    /// A packet of two streams: the first with the self-delimiting
    /// framing, the second with the framing of section 3.2. The decoder
    /// writes the samples of its 3 channels.
    #[test]
    fn a_multistream_packet_has_a_self_delimited_first_stream() {
        let packet = [
            toc(CELT_20_MS, true, 0),
            3,
            1,
            2,
            3,
            toc(CELT_20_MS, false, 0),
            4,
            5,
            6,
            7,
        ];
        let input = framed(&packet);
        let mut decoder = HardwareOpusDecoder::new(&multistream(48000, 3, 2, 1));
        let (reply, out) = decode(&mut decoder, 9, &input, 960 * 3 * 2);
        assert_eq!(reply.unwrap().data, output(input.len(), 960, true));
        assert!(out.iter().all(|&byte| byte == 0));

        // Streams of 20 and 10 ms differ: an invalid packet.
        let mut packet = packet;
        packet[5] = toc(CELT_10_MS, false, 0);
        let (reply, _) = decode(&mut decoder, 9, &framed(&packet), 960 * 3 * 2);
        assert_eq!(reply.unwrap(), Reply::with_result(RESULT_INVALID_PACKET));

        // The length of the first stream passes the packet.
        let packet = [toc(CELT_20_MS, true, 0), 9, 1, 2, 3];
        let (reply, _) = decode(&mut decoder, 9, &framed(&packet), 960 * 3 * 2);
        assert_eq!(reply.unwrap(), Reply::with_result(RESULT_INVALID_PACKET));
    }

    #[test]
    fn self_delimited_streams_give_their_length() {
        // Code 1: one length for both frames.
        let code_1 = [toc(CELT_20_MS, false, 1), 2, 1, 2, 3, 4, 0xee];
        assert_eq!(
            parse_stream(&code_1, true),
            Some(Stream {
                toc: code_1[0],
                count: 2,
                length: 6
            })
        );
        // Code 3, VBR with padding: a length of 2 for the first frame, 3
        // for the last, and 1 byte of padding.
        let code_3 = [
            toc(CELT_10_MS, false, 3),
            0xc2,
            1,
            2,
            3,
            1,
            2,
            3,
            4,
            5,
            0,
            0xee,
        ];
        assert_eq!(parse_stream(&code_3, true).map(|s| s.length), Some(11));
        // A length of two bytes: 252 + 4 * 12 = 300.
        let mut two_bytes = vec![toc(CELT_20_MS, false, 0), 252, 12];
        two_bytes.extend_from_slice(&[0; 300]);
        assert_eq!(parse_stream(&two_bytes, true).map(|s| s.length), Some(303));
        two_bytes.pop();
        assert_eq!(parse_stream(&two_bytes, true), None);
    }

    #[test]
    fn invalid_packets_break_the_rules_of_rfc_6716() {
        let invalid: [&[u8]; 7] = [
            // R4: code 1 with an odd number of bytes.
            &[toc(CELT_20_MS, false, 1), 1, 2, 3],
            // R3: code 2 with a first frame longer than the packet.
            &[toc(CELT_20_MS, false, 2), 5, 1, 2],
            // R5: code 3 without a frame count byte, and with 0 frames.
            &[toc(CELT_20_MS, false, 3)],
            &[toc(CELT_20_MS, false, 3), 0],
            // R5: three frames of 60 ms are longer than 120 ms.
            &[toc(SILK_60_MS, false, 3), 3, 1, 2, 3],
            // R6: CBR code 3 with bytes that do not divide by the count.
            &[toc(CELT_20_MS, false, 3), 3, 1, 2, 3, 4],
            // R7: more padding than the packet has.
            &[toc(CELT_20_MS, false, 3), 0x41, 9, 1],
        ];
        for packet in invalid {
            assert_eq!(packet_samples(packet, 1, 48000), None, "{packet:x?}");
        }
        // Two 60 ms frames are 120 ms.
        let longest = [toc(SILK_60_MS, false, 3), 2, 1, 2];
        assert_eq!(packet_samples(&longest, 1, 48000), Some(5760));
        // libopus takes no frame longer than 1275 bytes without a length.
        let mut long = vec![toc(CELT_20_MS, false, 0)];
        long.extend_from_slice(&[0; MAX_FRAME_LENGTH + 1]);
        assert_eq!(packet_samples(&long, 1, 48000), None);
        long.pop();
        assert_eq!(packet_samples(&long, 1, 48000), Some(960));
    }

    #[test]
    fn an_output_buffer_that_is_too_small_gets_nothing() {
        let input = framed(&[toc(CELT_20_MS, false, 0), 1, 2]);
        let mut decoder = HardwareOpusDecoder::new(&single(48000, 2));
        let (reply, out) = decode(&mut decoder, 0, &input, 960 * 2 * 2 - 1);
        assert_eq!(reply.unwrap(), Reply::with_result(RESULT_BUFFER_TOO_SMALL));
        assert!(out.iter().all(|&byte| byte == 0xaa));
    }

    #[test]
    fn a_truncated_packet_is_an_error() {
        let mut decoder = HardwareOpusDecoder::new(&single(48000, 2));
        let mut decode = |input: &[u8]| decode(&mut decoder, 8, input, 0x4000).0.unwrap();
        // The header says 3 bytes, and 2 follow it.
        let input = framed(&[toc(CELT_20_MS, false, 0), 1, 2]);
        assert_eq!(
            decode(&input[..input.len() - 1]),
            Reply::with_result(RESULT_BUFFER_TOO_SMALL)
        );
        // No packet after the header, or less than a header.
        assert_eq!(
            decode(&input[..PACKET_HEADER_SIZE]),
            Reply::with_result(RESULT_INPUT_DATA_TOO_SMALL)
        );
        assert_eq!(
            decode(&input[..3]),
            Reply::with_result(RESULT_INPUT_DATA_TOO_SMALL)
        );
        // A packet larger than the input part of the work buffer.
        let mut large = vec![toc(CELT_20_MS, false, 3), 2];
        large.extend_from_slice(&[0; SINGLE_STREAM_INPUT_SIZE as usize - 1]);
        assert_eq!(
            decode(&framed(&large)),
            Reply::with_result(RESULT_BUFFER_TOO_SMALL)
        );
        // A code 3 packet that ends after its TOC byte.
        assert_eq!(
            decode(&framed(&[toc(CELT_20_MS, false, 3)])),
            Reply::with_result(RESULT_INVALID_PACKET)
        );
        // An empty packet has no known output length.
        let empty = [framed(&[]), vec![0]].concat();
        assert!(matches!(
            decoder.decode(
                &mut TestContext::with_region(INPUT, empty.clone()),
                &Request {
                    command: 8,
                    sends: vec![Buffer {
                        address: INPUT,
                        size: empty.len() as u64
                    }],
                    receives: vec![Buffer::default()],
                    ..Request::default()
                }
            ),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn work_buffer_sizes_follow_ryujinx() {
        // The decoder of 2 channels: (0x5800 | 0x50) + 0x2160 + (0x2030 +
        // 120 * 4) * 2 + 21 * 16 + 0x54 = 0xbf74; of 1 channel, 0x9564.
        assert_eq!(opus_decoder_size(2), 0xbf74);
        assert_eq!(opus_decoder_size(1), 0x9564);
        let size = |parameters: Parameters, dsp| work_buffer_size(&parameters, dsp);
        let large = Parameters {
            large_frame_size: true,
            ..single(48000, 2)
        };
        // 0xbf74 + 0x600 + 2 * 1920 = 0xd474.
        assert_eq!(size(single(48000, 2), false), 0xd474);
        // 0x9564 + 0x600 + 1920 = 0xa2e4.
        assert_eq!(size(single(48000, 1), false), 0xa2e4);
        // 1920 / 6 = 320 at 8 kHz: 0x9564 + 0x600 + 0x140.
        assert_eq!(size(single(8000, 1), false), 0x9ca4);
        // 2 * 1920 / 3 = 1280 at 16 kHz: 0xbf74 + 0x600 + 0x500.
        assert_eq!(size(single(16000, 2), false), 0xca74);
        // Large frames: 2 * 5760 = 0x2d00.
        assert_eq!(size(large, false), 0xf274);
        // ExEx: no decoder part.
        assert_eq!(size(single(48000, 2), true), 0x1500);
        // 4 streams, 2 of them stereo, for 6 channels: 0x4564 * 2 +
        // 0x6774 * 2 + 0xb920 = 0x212d0, AlignUp(6000, 64) = 0x1780, and
        // 6 * 1920 = 0x2d00.
        assert_eq!(size(multistream(48000, 6, 4, 2), false), 0x25750);
        // 1 stereo stream: 0x6774 + 0xb920 + 0x600 + 0xf00.
        assert_eq!(size(multistream(48000, 2, 1, 1), false), 0x13594);
        assert_eq!(size(multistream(48000, 6, 4, 2), true), 0x4480);
    }

    fn manager_request(command: u32, data: Vec<u8>) -> Request {
        Request {
            message_type: 4,
            command,
            data,
            copy_handles: vec![WORK_BUFFER],
            pointers: vec![Buffer {
                address: PARAMETERS,
                size: MULTISTREAM_PARAMETER_EX_SIZE as u64,
            }],
            ..Request::default()
        }
    }

    fn words(words: &[i32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// A context with the transfer memory of the work buffer, and the
    /// multistream parameters `parameters` with `mapping`.
    fn manager_context(parameters: &[i32], mapping: &[u8]) -> TestContext {
        let mut bytes = words(parameters);
        bytes.extend_from_slice(mapping);
        bytes.resize(MULTISTREAM_PARAMETER_EX_SIZE, 0);
        let mut context = TestContext::with_region(PARAMETERS, bytes);
        context
            .transfer_memories
            .insert(WORK_BUFFER, (0x8000_0000, 0x1_0000));
        context
    }

    #[test]
    fn the_manager_gives_work_buffer_sizes_and_checks_parameters() {
        let mut manager = HardwareOpusDecoderManager;
        let mut context = manager_context(&[], &[]);
        let mut call = |command, data| {
            Session::invoke(&mut manager, &mut context, &manager_request(command, data)).unwrap()
        };
        assert_eq!(call(1, words(&[48000, 2])).data, 0xd474_u32.to_le_bytes());
        assert_eq!(
            call(5, words(&[48000, 2, 1, 0])).data,
            0xf274_u32.to_le_bytes()
        );
        assert_eq!(
            call(8, words(&[48000, 2, 0, 0])).data,
            0x1500_u32.to_le_bytes()
        );
        // Bad channel counts come first.
        assert_eq!(
            call(1, words(&[44100, 3])),
            Reply::with_result(RESULT_INVALID_CHANNEL_COUNT)
        );
        assert_eq!(
            call(1, words(&[44100, 2])),
            Reply::with_result(RESULT_INVALID_SAMPLE_RATE)
        );
        assert_eq!(context.warnings.len(), 1);

        // Multistream: 4 streams and 3 stereo streams are more than 6
        // channels, which GetWorkBufferSizeForMultiStream reports as a bad
        // sample rate.
        let mut context = manager_context(&[48000, 6, 4, 3], &[]);
        let reply = Session::invoke(&mut manager, &mut context, &manager_request(3, vec![]));
        assert_eq!(
            reply.unwrap(),
            Reply::with_result(RESULT_INVALID_SAMPLE_RATE)
        );
        let mut context = manager_context(&[48000, 6, 4, 2], &[]);
        let reply = Session::invoke(&mut manager, &mut context, &manager_request(3, vec![]));
        assert_eq!(reply.unwrap().data, 0x25750_u32.to_le_bytes());
    }

    #[test]
    fn the_manager_opens_decoders() {
        let mut manager = HardwareOpusDecoderManager;
        let mut context = manager_context(&[], &[]);
        let request = manager_request(0, words(&[48000, 2, 0x1_0000]));
        let reply = Session::invoke(&mut manager, &mut context, &request).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.objects.len(), 1);
        assert_eq!(context.objects[0].service_name(), "IHardwareOpusDecoder");

        // The decoder decodes for 2 channels at 48 kHz.
        let input = framed(&[toc(CELT_20_MS, false, 0), 1]);
        context.regions.push((INPUT, input.clone()));
        context.regions.push((OUTPUT, vec![0xaa; 960 * 4]));
        let mut decoder = context.objects.remove(0);
        let request = Request {
            command: 0,
            sends: vec![Buffer {
                address: INPUT,
                size: input.len() as u64,
            }],
            receives: vec![Buffer {
                address: OUTPUT,
                size: 960 * 4,
            }],
            ..Request::default()
        };
        let reply = decoder.invoke(&mut context, &request).unwrap();
        assert_eq!(reply.data, output(input.len(), 960, false));

        // Command 0 checks the sample rate first, and command 4 the
        // channel count first. No decoder opens.
        let bad = |command, data| {
            let mut context = manager_context(&[], &[]);
            let reply = Session::invoke(
                &mut HardwareOpusDecoderManager,
                &mut context,
                &manager_request(command, data),
            )
            .unwrap();
            assert!(context.objects.is_empty());
            reply.result
        };
        assert_eq!(
            bad(0, words(&[44100, 3, 0x1_0000])),
            RESULT_INVALID_SAMPLE_RATE
        );
        assert_eq!(
            bad(4, words(&[44100, 3, 0, 0, 0x1_0000])),
            RESULT_INVALID_CHANNEL_COUNT
        );

        // Without the transfer memory of the work buffer, the request is
        // an error.
        let mut request = manager_request(0, words(&[48000, 2, 0x1_0000]));
        request.copy_handles.clear();
        assert!(Session::invoke(&mut manager, &mut context, &request).is_err());
    }

    #[test]
    fn the_manager_opens_multistream_decoders() {
        let open = |command, parameters: &[i32], mapping: &[u8]| {
            let mut context = manager_context(parameters, mapping);
            let request = manager_request(command, words(&[0x1_0000, 0]));
            let reply = Session::invoke(&mut HardwareOpusDecoderManager, &mut context, &request);
            (reply.unwrap().result, context.objects.len())
        };
        assert_eq!(open(2, &[48000, 3, 2, 1], &[0, 1, 2]), (RESULT_SUCCESS, 1));
        // Ex: the flags and a reserved word come before the mapping.
        assert_eq!(
            open(6, &[48000, 3, 2, 1, 0, 0], &[0, 255, 2]),
            (RESULT_SUCCESS, 1)
        );
        // Channel 2 maps to decoded channel 3, and 2 streams with one
        // stereo stream decode 3 channels.
        assert_eq!(open(2, &[48000, 3, 2, 1], &[0, 1, 3]), (RESULT_BAD_ARG, 0));
        assert_eq!(
            open(2, &[48000, 3, 3, 1], &[0, 1, 2]),
            (RESULT_INVALID_NUMBER_OF_STREAMS, 0)
        );
        assert_eq!(
            open(2, &[48000, 0, 1, 0], &[]),
            (RESULT_INVALID_CHANNEL_COUNT, 0)
        );
    }

    #[test]
    fn set_context_succeeds() {
        let mut decoder = HardwareOpusDecoder::new(&single(48000, 2));
        for command in [1, 3] {
            let request = Request {
                command,
                ..Request::default()
            };
            let reply = Session::invoke(&mut decoder, &mut TestContext::default(), &request);
            assert_eq!(reply.unwrap(), Reply::with_result(RESULT_SUCCESS));
        }
    }
}

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The sound mixer of Switch 2 programs: "audsmx:u"
//! (nn::audio::sysmix::IUserSessionManager), its user session
//! (nn::audio::sysmix::IUserSession) and its streams
//! (nn::audio::sysmix::IExternalStreamSession). The interface names are the
//! names of Eglantine (src/core/hle/service/audio/
//! nx2_audio_device_manager.h). The Switchbrew Audio_services page gives
//! only command IDs, so the meaning of the arguments and the values is not
//! known. Each command gives the answer of Lichii
//! (src/core/hle/service/audio/nx2_audio_device_manager.h and
//! nx2_sysmix.cpp) and writes a warning. A command that Lichii does not
//! answer is not in the tables, and gives an error that names it.
//!
//! A stream is a ring of PCM frames in the memory of the program, which
//! CreateStream gives. The read cursor is at 0x44, the write cursor at
//! 0x1004 and the frames at 0x1040. The cursors count frames modulo the
//! frame count + 1 (Lichii nx2_sysmix.cpp; docs/nx2/microphone.md). The
//! program owns the write cursor of an output stream and the read cursor
//! of an input stream. Smac owns the other cursor.
//!
//! Smac plays no sound. In each audio frame period (5 ms), it takes up to
//! one block of 240 frames, the frames of 5 ms at 48 kHz, out of each
//! engaged output stream, as the null sink of Lichii does
//! (docs/nx2/sysmix-output.md; null_sink.h, SysmixQueueLimit). It puts up
//! to one block of silence into each engaged input stream, as Lichii does
//! when the host has no microphone (nx2_sysmix.cpp, UseSilentInput). The
//! output devices of auddmg:u (`crate::audio_device_manager`) start and
//! stop the streams.

use std::collections::BTreeMap;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::audio::AUDIO_FRAME_PERIOD;
use crate::audio_update::{RESULT_INVALID_ADDRESS_INFO, RESULT_OPERATION_FAILED};
use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::{CURRENT_PROCESS_HANDLE, RESULT_SUCCESS, TaskContext};
use crate::service::{Command, Context, Registry, Service};

/// The audio result codes (module 153) that Lichii gives
/// (src/core/hle/service/audio/errors.h).
const fn audio_result(description: u32) -> u32 {
    (description << 9) | 153
}
pub const RESULT_NOT_FOUND: u32 = audio_result(1);
pub const RESULT_INSUFFICIENT_BUFFER: u32 = audio_result(4);
pub const RESULT_NOT_SUPPORTED: u32 = audio_result(513);
pub const RESULT_INVALID_ARGUMENT: u32 = audio_result(900);
pub const RESULT_INVALID_HANDLE: u32 = audio_result(1536);

/// The offsets of the read cursor, the write cursor and the frames in the
/// memory of a stream (Lichii nx2_sysmix.cpp, ReadOffset, WriteOffset and
/// PayloadOffset).
const READ_CURSOR: u64 = 0x44;
const WRITE_CURSOR: u64 = 0x1004;
const PAYLOAD: u64 = 0x1040;

/// The only sample rate of the streams (Lichii nx2_sysmix.cpp,
/// IsFormatSupported).
pub const SAMPLE_RATE: u32 = 48_000;

/// The frames that a stream moves in each audio frame period: 240, the
/// block of Lichii (nx2_sysmix.cpp, BlockFrames).
pub const BLOCK_FRAMES: u32 =
    (SAMPLE_RATE as u128 * AUDIO_FRAME_PERIOD.as_micros() / 1_000_000) as u32;

/// The sample types that the streams take (Lichii nx2_sysmix.cpp; the
/// values of Eden audio_core SampleFormat).
const SAMPLE_PCM_INT16: u32 = 2;
const SAMPLE_PCM_FLOAT: u32 = 5;

/// The channels of 5.1, the most channels of an output stream.
const SURROUND_CHANNELS: u32 = 6;

/// The creation flags that CreateStream takes for an output and for an
/// input stream (Lichii nx2_sysmix.cpp, ValidateRegion).
const OUTPUT_CREATION_FLAGS: u32 = 0x24;
const INPUT_CREATION_FLAGS: u32 = 2;

/// The memory of a stream is whole pages, at least two (Lichii
/// nx2_sysmix.cpp, ValidateRegion).
const RING_PAGE: u64 = 0x1000;
const MIN_RING_SIZE: u64 = 2 * RING_PAGE;

/// The parts of the minimum memory size of a stream (Lichii
/// nx2_sysmix.cpp, Open): a page, 0x40 bytes and the time stamps of an
/// output stream, and the frames, each part but the page aligned to 64
/// bytes. An output stream has time stamps of 8 bytes for at most 16
/// frames.
const CURSOR_BLOCK: u64 = 0x40;
const TIMESTAMP_FRAMES: u64 = 16;
const TIMESTAMP_SIZE: u64 = 8;
const PART_ALIGNMENT: u64 = 64;

/// The largest gain of SetStreamGain (Lichii nx2_sysmix.cpp, SetGain).
const MAX_GAIN: f32 = 128.0;

/// The data notification modes of AcquireStreamDataEvent: no
/// notification, and an event when the free frames of an output stream or
/// the filled frames of an input stream reach the threshold (Lichii
/// nx2_sysmix.cpp, SetDataNotification and Notify).
const NOTIFY_OFF: u32 = 0;
const NOTIFY_THRESHOLD: u32 = 2;

/// The states that GetStreamState gives (Lichii nx2_sysmix.cpp,
/// GetState): closed or stopped by a fault, open, and open and engaged.
const STATE_CLOSED: u32 = 0;
const STATE_OPEN: u32 = 1;
const STATE_ENGAGED: u32 = 2;

/// The direction of a stream. The device ID of the devices of auddmg:u
/// and the device of CreateStream are 1 for output and 2 for input, and
/// the device functionality of auddmg:u has the same values (Lichii
/// nx2_audio_device_manager.h, CreateStream, AttachStream and
/// GetVirtualOutputDeviceProperties).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Output,
    Input,
}

impl Direction {
    /// The direction of the device ID or functionality `value`.
    pub fn from_id(value: u32) -> Option<Direction> {
        match value {
            1 => Some(Direction::Output),
            2 => Some(Direction::Input),
            _ => None,
        }
    }

    /// The device ID and functionality of the direction.
    pub fn id(self) -> u32 {
        match self {
            Direction::Output => 1,
            Direction::Input => 2,
        }
    }

    fn creation_flags(self) -> u32 {
        match self {
            Direction::Output => OUTPUT_CREATION_FLAGS,
            Direction::Input => INPUT_CREATION_FLAGS,
        }
    }

    /// True if a stream of the direction takes the format: S16 or F32
    /// samples at 48 kHz, output in stereo or 5.1 and input in mono or
    /// stereo (Lichii nx2_sysmix.cpp, IsFormatSupported and
    /// IsInputFormatSupported).
    pub fn supports(self, sample_type: u32, channels: u32, sample_rate: u32) -> bool {
        let channels_supported = match self {
            Direction::Output => channels == 2 || channels == SURROUND_CHANNELS,
            Direction::Input => channels == 1 || channels == 2,
        };
        sample_bytes(sample_type).is_some() && channels_supported && sample_rate == SAMPLE_RATE
    }
}

/// The bytes of a sample of `sample_type`.
fn sample_bytes(sample_type: u32) -> Option<u32> {
    match sample_type {
        SAMPLE_PCM_INT16 => Some(2),
        SAMPLE_PCM_FLOAT => Some(4),
        _ => None,
    }
}

fn align_up(value: u64, alignment: u64) -> u64 {
    value.div_ceil(alignment) * alignment
}

/// What a stream uses: the memory of its ring and the events of the
/// services. A service reaches them through its context, and the audio
/// task through the task context.
pub trait Host {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error>;
    fn signal_event(&mut self, id: EventId);
    fn warn(&mut self, text: String);
}

/// The audio task reads the rings as the program and writes them through
/// the mapping of a service.
impl Host for TaskContext<'_> {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        TaskContext::read(self, address, bytes)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.write_mapped(address, bytes)
    }

    fn signal_event(&mut self, id: EventId) {
        TaskContext::signal_event(self, id);
    }

    fn warn(&mut self, text: String) {
        TaskContext::warn(self, text);
    }
}

/// The host of a stream in a service: the memory of the client.
pub(crate) struct Client<'a>(pub(crate) &'a mut dyn Context);

impl Host for Client<'_> {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        self.0.read(address, bytes)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.0.write(address, bytes)
    }

    fn signal_event(&mut self, id: EventId) {
        self.0.signal_event(id);
    }

    fn warn(&mut self, text: String) {
        self.0.warn(text);
    }
}

fn read_u32(host: &mut dyn Host, address: u64) -> Result<u32, String> {
    let mut bytes = [0; 4];
    host.read(address, &mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(u32::from_le_bytes(bytes))
}

fn write_u32(host: &mut dyn Host, address: u64, value: u32) -> Result<(), String> {
    host.write(address, &value.to_le_bytes())
        .map_err(|error| error.to_string())
}

/// Checks the memory of a stream for CreateStream and OpenStream, as
/// Lichii does (nx2_sysmix.cpp, ValidateRegion): the creation flags of the
/// direction, and whole pages that the program can read, at least two.
/// Gives the result.
fn check_ring_memory(
    host: &mut dyn Host,
    direction: Direction,
    address: u64,
    size: u64,
    creation_flags: u32,
) -> u32 {
    if creation_flags != direction.creation_flags() {
        return RESULT_NOT_SUPPORTED;
    }
    let Some(end) = address.checked_add(size) else {
        return RESULT_INVALID_ADDRESS_INFO;
    };
    if address == 0
        || !address.is_multiple_of(RING_PAGE)
        || !size.is_multiple_of(RING_PAGE)
        || size < MIN_RING_SIZE
    {
        return RESULT_INVALID_ADDRESS_INFO;
    }
    // Lichii checks that each page is mapped
    // (IsValidVirtualAddressRange). Smac reads a byte of each page.
    let mut page = address;
    while page < end {
        if host.read(page, &mut [0]).is_err() {
            return RESULT_INVALID_ADDRESS_INFO;
        }
        page += RING_PAGE;
    }
    RESULT_SUCCESS
}

/// The format of OpenStream: six u32 values (Lichii
/// nx2_audio_device_manager.h, INx2SysmixStreamSession::OpenStream).
#[derive(Clone, Copy, Debug)]
struct Format {
    sample_type: u32,
    channels: u32,
    sample_rate: u32,
    frames: u32,
    prefill: u32,
    flags: u32,
}

impl Format {
    fn parse(request: &Request) -> Option<Format> {
        let value = |index: usize| request.bytes::<4>(index * 4).map(u32::from_le_bytes);
        Some(Format {
            sample_type: value(0)?,
            channels: value(1)?,
            sample_rate: value(2)?,
            frames: value(3)?,
            prefill: value(4)?,
            flags: value(5)?,
        })
    }
}

/// The ring of an open stream.
#[derive(Clone, Copy, Debug)]
struct Ring {
    /// The frame count + 1: the cursors count modulo it.
    slots: u32,
    frame_bytes: u32,
    /// Where Smac left its cursor: the read cursor of an output stream and
    /// the write cursor of an input stream.
    own: u32,
}

/// The cursors of a ring, and the frames between them.
#[derive(Clone, Copy, Debug)]
struct Occupancy {
    read: u32,
    write: u32,
    filled: u32,
}

/// A stream of audsmx:u, as Lichii keeps it (nx2_sysmix.cpp,
/// SysmixOutput).
struct Stream {
    id: u32,
    direction: Direction,
    /// The address and the size of the memory of the ring.
    address: u64,
    size: u64,
    creation_flags: u32,
    state_event: EventId,
    data_event: EventId,
    /// The ring of an open stream.
    ring: Option<Ring>,
    engaged: bool,
    /// True after the memory of the ring failed. The stream moves no
    /// frames until it opens again.
    faulted: bool,
    /// The threshold of data notification mode 2, or `None` for mode 0.
    threshold: Option<u32>,
    /// The gain, which changes nothing: Smac plays no sound and captures
    /// silence.
    gain: f32,
}

impl Stream {
    /// GetStreamState (Lichii nx2_sysmix.cpp, GetState).
    fn state(&self) -> u32 {
        match self.ring {
            Some(_) if !self.faulted && self.engaged => STATE_ENGAGED,
            Some(_) if !self.faulted => STATE_OPEN,
            _ => STATE_CLOSED,
        }
    }

    /// The ring of a stream that is open and not stopped by a fault.
    fn live_ring(&self) -> Option<Ring> {
        self.ring.filter(|_| !self.faulted)
    }

    /// OpenStream: checks the format and the memory, and opens the ring,
    /// not engaged, as Lichii does (nx2_sysmix.cpp, Open). Gives the
    /// result.
    fn open(&mut self, format: Format, host: &mut dyn Host) -> u32 {
        if self.ring.is_some() {
            return RESULT_OPERATION_FAILED;
        }
        let Some(bytes_per_sample) = sample_bytes(format.sample_type).filter(|_| {
            self.direction
                .supports(format.sample_type, format.channels, format.sample_rate)
                && format.prefill == 0
                && format.flags == 0
        }) else {
            return RESULT_NOT_SUPPORTED;
        };
        if format.frames == 0 || format.frames >= i32::MAX as u32 {
            return RESULT_INVALID_ARGUMENT;
        }
        let result = check_ring_memory(
            host,
            self.direction,
            self.address,
            self.size,
            self.creation_flags,
        );
        if result != RESULT_SUCCESS {
            return result;
        }
        // The values are small: slots < 2^31 and frame_bytes <= 24.
        let slots = format.frames + 1;
        let frame_bytes = format.channels * bytes_per_sample;
        let payload = u64::from(slots) * u64::from(frame_bytes);
        let timestamps = match self.direction {
            Direction::Output => u64::from(slots).min(TIMESTAMP_FRAMES) * TIMESTAMP_SIZE,
            Direction::Input => 0,
        };
        let minimum = align_up(
            RING_PAGE
                + align_up(CURSOR_BLOCK + timestamps, PART_ALIGNMENT)
                + align_up(payload, PART_ALIGNMENT),
            RING_PAGE,
        );
        if self.size < minimum || PAYLOAD + payload > self.size {
            return RESULT_INSUFFICIENT_BUFFER;
        }
        let cursors = read_u32(host, self.address + READ_CURSOR)
            .and_then(|read| Ok((read, read_u32(host, self.address + WRITE_CURSOR)?)));
        let (read, write) = match cursors {
            Ok((read, write)) if read < slots && write < slots => (read, write),
            _ => return RESULT_INVALID_ADDRESS_INFO,
        };
        let own = match self.direction {
            Direction::Output => read,
            Direction::Input => write,
        };
        let ring = Ring {
            slots,
            frame_bytes,
            own,
        };
        self.ring = Some(ring);
        self.faulted = false;
        self.engaged = false;
        self.gain = 1.0;
        host.signal_event(self.state_event);
        self.notify(ring, (write + slots - read) % slots, host);
        RESULT_SUCCESS
    }

    /// CloseStream (Lichii nx2_sysmix.cpp, Close).
    fn close(&mut self, host: &mut dyn Host) {
        self.ring = None;
        self.engaged = false;
        self.threshold = None;
        host.signal_event(self.state_event);
    }

    /// Starts or stops the stream (Lichii nx2_sysmix.cpp, SetEngaged).
    /// Gives the result.
    fn set_engaged(&mut self, engaged: bool, host: &mut dyn Host) -> u32 {
        if self.live_ring().is_none() {
            return RESULT_OPERATION_FAILED;
        }
        if self.engaged != engaged {
            self.engaged = engaged;
            host.signal_event(self.state_event);
        }
        RESULT_SUCCESS
    }

    /// AcquireStreamDataEvent and ReleaseStreamDataEvent: sets the data
    /// notification (Lichii nx2_sysmix.cpp, SetDataNotification). Gives the
    /// result.
    fn set_notification(&mut self, mode: u32, threshold: i32, host: &mut dyn Host) -> u32 {
        if mode != NOTIFY_OFF && mode != NOTIFY_THRESHOLD {
            return RESULT_NOT_SUPPORTED;
        }
        let Some(ring) = self.live_ring() else {
            return RESULT_INVALID_ARGUMENT;
        };
        let Some(threshold) = u32::try_from(threshold)
            .ok()
            .filter(|&threshold| threshold < ring.slots)
        else {
            return RESULT_INVALID_ARGUMENT;
        };
        let occupancy = match self.occupancy(ring, host) {
            Ok(occupancy) => occupancy,
            Err(why) => return self.fault(&why, host),
        };
        self.threshold = (mode == NOTIFY_THRESHOLD).then_some(threshold);
        self.notify(ring, occupancy.filled, host);
        RESULT_SUCCESS
    }

    /// PurgeStream: moves the read cursor past up to `frames` frames, or
    /// past all of them if `frames` is 0, as Lichii does (nx2_sysmix.cpp,
    /// Purge). Gives the result and the frames that it purged. Lichii
    /// writes the read cursor with a compare and exchange, because the
    /// program owns it in an input stream; Smac writes it once.
    fn purge(&mut self, frames: u32, host: &mut dyn Host) -> (u32, u32) {
        let Some(ring) = self.live_ring() else {
            return (RESULT_OPERATION_FAILED, 0);
        };
        let occupancy = match self.occupancy(ring, host) {
            Ok(occupancy) => occupancy,
            Err(why) => return (self.fault(&why, host), 0),
        };
        let count = if frames == 0 {
            occupancy.filled
        } else {
            frames.min(occupancy.filled)
        };
        let next = (occupancy.read + count) % ring.slots;
        if let Err(why) = write_u32(host, self.address + READ_CURSOR, next) {
            return (self.fault(&why, host), 0);
        }
        if self.direction == Direction::Output {
            self.set_own(next);
        }
        let ring = self.ring.unwrap_or(ring);
        match self.occupancy(ring, host) {
            Ok(occupancy) => {
                self.notify(ring, occupancy.filled, host);
                (RESULT_SUCCESS, count)
            }
            Err(why) => (self.fault(&why, host), 0),
        }
    }

    /// SetStreamGain (Lichii nx2_sysmix.cpp, SetGain): a gain from 0 to
    /// 128, with no ramp. Gives the result.
    fn set_gain(&mut self, gain: f32, ramp_ns: i64) -> u32 {
        if ramp_ns != 0 {
            return RESULT_NOT_SUPPORTED;
        }
        if !gain.is_finite() || !(0.0..=MAX_GAIN).contains(&gain) {
            return RESULT_INVALID_ARGUMENT;
        }
        self.gain = gain;
        RESULT_SUCCESS
    }

    fn set_own(&mut self, cursor: u32) {
        if let Some(ring) = self.ring.as_mut() {
            ring.own = cursor;
        }
    }

    /// The cursors of the ring, if both are in the ring and the cursor of
    /// Smac is where Smac left it (Lichii nx2_sysmix.cpp, ReadOccupancy).
    /// Else the reason.
    fn occupancy(&self, ring: Ring, host: &mut dyn Host) -> Result<Occupancy, String> {
        let read = read_u32(host, self.address + READ_CURSOR)?;
        let write = read_u32(host, self.address + WRITE_CURSOR)?;
        if read >= ring.slots || write >= ring.slots {
            return Err(format!(
                "the cursors {read} and {write} are not below the {} slots of the ring",
                ring.slots
            ));
        }
        let own = match self.direction {
            Direction::Output => read,
            Direction::Input => write,
        };
        if own != ring.own {
            return Err(format!(
                "the program moved the cursor of Smac from {} to {own}",
                ring.own
            ));
        }
        Ok(Occupancy {
            read,
            write,
            filled: (write + ring.slots - read) % ring.slots,
        })
    }

    /// Stops the stream after its memory failed, and signals its state
    /// event, as Lichii does (nx2_sysmix.cpp, Fault). Gives the result of
    /// Lichii.
    fn fault(&mut self, why: &str, host: &mut dyn Host) -> u32 {
        self.faulted = true;
        self.engaged = false;
        host.signal_event(self.state_event);
        host.warn(format!(
            "sysmix stream {}: {why}; the stream stops, as Lichii stops it \
             (nx2_sysmix.cpp, Fault)",
            self.id
        ));
        RESULT_INVALID_ADDRESS_INFO
    }

    /// Signals the data event in mode 2 if the free frames of an output
    /// stream or the filled frames of an input stream reach the threshold
    /// (Lichii nx2_sysmix.cpp, Notify).
    fn notify(&self, ring: Ring, filled: u32, host: &mut dyn Host) {
        let available = match self.direction {
            Direction::Output => ring.slots - 1 - filled,
            Direction::Input => filled,
        };
        if self
            .threshold
            .is_some_and(|threshold| available >= threshold)
        {
            host.signal_event(self.data_event);
        }
    }

    /// One audio frame period of the stream: an engaged stream moves up to
    /// a block of frames, and the data event comes if the threshold is
    /// reached (Lichii nx2_sysmix.cpp, Pump).
    fn pump(&mut self, host: &mut dyn Host) {
        let Some(ring) = self.live_ring() else {
            return;
        };
        let occupancy = match self.occupancy(ring, host) {
            Ok(occupancy) => occupancy,
            Err(why) => {
                self.fault(&why, host);
                return;
            }
        };
        if !self.engaged {
            self.notify(ring, occupancy.filled, host);
            return;
        }
        let moved = match self.direction {
            Direction::Output => self.play(ring, occupancy, host),
            Direction::Input => self.capture(ring, occupancy, host),
        };
        let occupancy = moved.and_then(|ring| self.occupancy(ring, host));
        match occupancy {
            Ok(occupancy) => self.notify(ring, occupancy.filled, host),
            Err(why) => {
                self.fault(&why, host);
            }
        }
    }

    /// Takes up to a block of frames out of an output ring, which Smac does
    /// not play. A short block is taken whole, as the null sink of Lichii
    /// takes it (nx2_sysmix.cpp, Pump, which pads it with silence). Gives
    /// the ring after the move.
    fn play(
        &mut self,
        ring: Ring,
        occupancy: Occupancy,
        host: &mut dyn Host,
    ) -> Result<Ring, String> {
        let taken = occupancy.filled.min(BLOCK_FRAMES);
        if taken > 0 {
            let next = (occupancy.read + taken) % ring.slots;
            write_u32(host, self.address + READ_CURSOR, next)?;
            self.set_own(next);
        }
        Ok(self.ring.unwrap_or(ring))
    }

    /// Puts up to a block of silent frames into the free frames of an
    /// input ring, then moves the write cursor, as Lichii does with its
    /// silent input (nx2_sysmix.cpp, Pump and UseSilentInput). Gives the
    /// ring after the move.
    fn capture(
        &mut self,
        ring: Ring,
        occupancy: Occupancy,
        host: &mut dyn Host,
    ) -> Result<Ring, String> {
        let count = (ring.slots - 1 - occupancy.filled).min(BLOCK_FRAMES);
        if count == 0 {
            return Ok(ring);
        }
        // OpenStream checked that the frames fit in the memory of the ring.
        let first = count.min(ring.slots - occupancy.write);
        let silence = vec![0; (count * ring.frame_bytes) as usize];
        let (head, tail) = silence.split_at((first * ring.frame_bytes) as usize);
        let frame_address =
            self.address + PAYLOAD + u64::from(occupancy.write) * u64::from(ring.frame_bytes);
        host.write(frame_address, head)
            .map_err(|error| error.to_string())?;
        if !tail.is_empty() {
            host.write(self.address + PAYLOAD, tail)
                .map_err(|error| error.to_string())?;
        }
        // The program reads the frames after it sees the new cursor.
        fence(Ordering::Release);
        let next = (occupancy.write + count) % ring.slots;
        write_u32(host, self.address + WRITE_CURSOR, next)?;
        self.set_own(next);
        Ok(self.ring.unwrap_or(ring))
    }
}

/// The streams of the process, by ID, which audsmx:u creates and the
/// devices of auddmg:u start and stop. The process has one owner of all
/// streams: Lichii checks that the process of a call owns the stream
/// (IsOwnedBy), and Smac runs one process.
#[derive(Clone, Default)]
pub struct Streams(Arc<Mutex<StreamTable>>);

#[derive(Default)]
struct StreamTable {
    streams: BTreeMap<u32, Stream>,
    /// The ID of the last stream. The IDs start at 1 (Lichii
    /// nx2_audio_device_manager.h, Nx2SysmixStreams::next_id).
    last_id: u32,
}

impl Streams {
    fn lock(&self) -> MutexGuard<'_, StreamTable> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// One audio frame period of each stream (Lichii
    /// nx2_audio_device_manager.h, Nx2SysmixStreams, whose timer pumps
    /// each stream every 5 ms).
    pub fn pump(&self, host: &mut dyn Host) {
        for stream in self.lock().streams.values_mut() {
            stream.pump(host);
        }
    }

    /// Starts or stops the stream `id`. Gives the result (Lichii
    /// nx2_audio_device_manager.h, Nx2SysmixStreams::SetEngaged).
    pub fn set_engaged(&self, id: u32, engaged: bool, host: &mut dyn Host) -> u32 {
        match self.lock().streams.get_mut(&id) {
            Some(stream) => stream.set_engaged(engaged, host),
            None => RESULT_NOT_FOUND,
        }
    }

    /// AttachStream of auddmg:u: starts the stream `id` if its direction is
    /// the device functionality `functionality`. Gives the result (Lichii
    /// nx2_audio_device_manager.h, Nx2SysmixStreams::Attach).
    pub fn attach(&self, id: u32, functionality: u32, host: &mut dyn Host) -> u32 {
        match self.lock().streams.get_mut(&id) {
            Some(stream) if functionality == stream.direction.id() => {
                stream.set_engaged(true, host)
            }
            Some(_) => RESULT_NOT_SUPPORTED,
            None => RESULT_NOT_FOUND,
        }
    }
}

/// Registers audsmx:u, whose streams are `streams`.
pub fn register(registry: &mut Registry, streams: &Streams) {
    let streams = streams.clone();
    registry.register_with(move || UserSessionManager {
        streams: streams.clone(),
    });
}

/// The name of the call of `request` to the service `S`, for warnings.
fn call<S: Service>(request: &Request) -> String {
    format!("{} {}", S::NAME, request.command)
}

/// The reply of `call`, which has no public documentation: `result` and
/// `data`, the answer of Lichii. Writes a warning.
pub(crate) fn lichii_reply(
    context: &mut dyn Context,
    call: &str,
    result: u32,
    data: Vec<u8>,
) -> Reply {
    let answer = if result == RESULT_SUCCESS {
        "success".to_string()
    } else {
        format!("the result {result:#x}")
    };
    let output = if data.is_empty() {
        String::new()
    } else {
        format!(" and {data:02x?}")
    };
    context.warn(format!(
        "{call} has no public documentation of its arguments and output; \
         Smac gives {answer}{output}, as Lichii does"
    ));
    Reply {
        result,
        data,
        ..Reply::default()
    }
}

/// The error for a request whose input is shorter than `size` bytes.
pub(crate) fn short_input(call: &str, request: &Request, size: usize) -> Error {
    Error::Unsupported(format!(
        "{call} with {} bytes of input, not {size}",
        request.data.len()
    ))
}

/// The u32 at `offset` of the input of `call`.
pub(crate) fn input_u32(call: &str, request: &Request, offset: usize) -> Result<u32, Error> {
    request
        .bytes::<4>(offset)
        .map(u32::from_le_bytes)
        .ok_or_else(|| short_input(call, request, offset + 4))
}

/// audsmx:u (nn::audio::sysmix::IUserSessionManager).
pub struct UserSessionManager {
    streams: Streams,
}

impl UserSessionManager {
    /// OpenUserSession (0): Switchbrew gives a PID, a process handle, a
    /// u32 and a u64 pid_reserved. Lichii gives a user session if the copy
    /// handle is the process of the caller, else InvalidHandle
    /// (nx2_audio_device_manager.h, INx2AudioSoundMixerService::
    /// OpenUserSession). The current process pseudo-handle is the only
    /// process handle of Smac. Switchbrew says that the console gives an
    /// error when the PID already has a user session; Lichii does not, and
    /// Smac does not either.
    fn open_user_session(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        if request.copy_handles != [CURRENT_PROCESS_HANDLE] {
            return Ok(lichii_reply(
                context,
                &call,
                RESULT_INVALID_HANDLE,
                Vec::new(),
            ));
        }
        context.output_object(Box::new(UserSession {
            streams: self.streams.clone(),
        }));
        Ok(lichii_reply(context, &call, RESULT_SUCCESS, Vec::new()))
    }
}

impl Service for UserSessionManager {
    const NAME: &'static str = "audsmx:u";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "OpenUserSession (Lichii's name)",
        handler: UserSessionManager::open_user_session,
    }];
}

/// The user session of audsmx:u (nn::audio::sysmix::IUserSession; Lichii
/// nx2_audio_device_manager.h, INx2SysmixUserSession).
pub struct UserSession {
    streams: Streams,
}

/// The size of the input of CreateStream: a u32 device, u32 creation
/// flags, a u64 applet resource user ID, and the u64 address and size of
/// the memory of the ring.
const CREATE_STREAM_INPUT: usize = 0x20;

impl UserSession {
    /// CreateStream (1): takes a u32 device (1 output, 2 input), u32
    /// creation flags, a u64 applet resource user ID, the u64 address and
    /// size of the memory of the ring, and a name in a send buffer. Gives
    /// the u32 ID of the stream and an IExternalStreamSession (Lichii
    /// nx2_audio_device_manager.h, INx2SysmixUserSession::CreateStream).
    /// Smac does not use the name.
    fn create_stream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let input = |offset| request.bytes::<8>(offset).map(u64::from_le_bytes);
        let (Some(device), Some(creation_flags), Some(address), Some(size)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<4>(4).map(u32::from_le_bytes),
            input(0x10),
            input(0x18),
        ) else {
            return Err(short_input(&call, request, CREATE_STREAM_INPUT));
        };
        let checked = match Direction::from_id(device) {
            Some(direction) => {
                match check_ring_memory(
                    &mut Client(context),
                    direction,
                    address,
                    size,
                    creation_flags,
                ) {
                    RESULT_SUCCESS => Ok(direction),
                    result => Err(result),
                }
            }
            None => Err(RESULT_INVALID_ARGUMENT),
        };
        let direction = match checked {
            Ok(direction) => direction,
            Err(result) => return Ok(lichii_reply(context, &call, result, Vec::new())),
        };
        let id = {
            let mut table = self.streams.lock();
            let id = table
                .last_id
                .checked_add(1)
                .ok_or_else(|| Error::Unsupported(format!("{call}: no stream IDs are left")))?;
            table.last_id = id;
            table.streams.insert(
                id,
                Stream {
                    id,
                    direction,
                    address,
                    size,
                    creation_flags,
                    state_event: context.create_event(),
                    data_event: context.create_event(),
                    ring: None,
                    engaged: false,
                    faulted: false,
                    threshold: None,
                    gain: 1.0,
                },
            );
            id
        };
        context.output_object(Box::new(StreamSession {
            streams: self.streams.clone(),
            id,
        }));
        Ok(lichii_reply(
            context,
            &call,
            RESULT_SUCCESS,
            id.to_le_bytes().to_vec(),
        ))
    }

    /// EngageStreams (2) and DisengageStreams (3): take the u32 IDs of
    /// streams in a send buffer, and start or stop each one, up to the
    /// first failure. A buffer that is not whole IDs gives InvalidArgument
    /// (Lichii nx2_audio_device_manager.h, INx2SysmixUserSession::
    /// SetEngaged).
    fn set_engaged(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let engaged = request.command == 2;
        let buffer = auto_select(&request.sends, &request.pointers, 0).unwrap_or_default();
        let result = if buffer.size.is_multiple_of(4) {
            let mut result = RESULT_SUCCESS;
            for index in 0..buffer.size / 4 {
                let address = buffer.address.checked_add(index * 4).ok_or_else(|| {
                    Error::Unsupported(format!("{call} with a buffer that ends past 2^64"))
                })?;
                let mut id = [0; 4];
                context.read(address, &mut id)?;
                result =
                    self.streams
                        .set_engaged(u32::from_le_bytes(id), engaged, &mut Client(context));
                if result != RESULT_SUCCESS {
                    break;
                }
            }
            result
        } else {
            RESULT_INVALID_ARGUMENT
        };
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }
}

impl Service for UserSession {
    const NAME: &'static str = "sysmix::IUserSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "CreateStream (Lichii's name)",
            handler: UserSession::create_stream,
        },
        Command {
            id: 2,
            name: "EngageStreams (Lichii's name)",
            handler: UserSession::set_engaged,
        },
        Command {
            id: 3,
            name: "DisengageStreams (Lichii's name)",
            handler: UserSession::set_engaged,
        },
    ];
}

/// A stream of audsmx:u (nn::audio::sysmix::IExternalStreamSession; Lichii
/// nx2_audio_device_manager.h, INx2SysmixStreamSession). The stream leaves
/// the stream list when the session closes.
pub struct StreamSession {
    streams: Streams,
    id: u32,
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.streams.lock().streams.remove(&self.id);
    }
}

impl StreamSession {
    /// Runs `f` on the stream of the session, with the memory of the
    /// client.
    fn with_stream<T>(
        &self,
        context: &mut dyn Context,
        f: impl FnOnce(&mut Stream, &mut dyn Host) -> T,
    ) -> Result<T, Error> {
        let mut table = self.streams.lock();
        let stream = table.streams.get_mut(&self.id).ok_or_else(|| {
            Error::Unsupported(format!(
                "sysmix stream {} is not in the stream list",
                self.id
            ))
        })?;
        Ok(f(stream, &mut Client(context)))
    }

    /// OpenStream (0): takes a u32 sample type, u32 channels, a u32 sample
    /// rate, a u32 frame count, a u32 prefill and u32 flags, and gives the
    /// result of `Stream::open`.
    fn open_stream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let format = Format::parse(request).ok_or_else(|| short_input(&call, request, 24))?;
        let result = self.with_stream(context, |stream, host| stream.open(format, host))?;
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }

    /// CloseStream (1): success.
    fn close_stream(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        self.with_stream(context, |stream, host| stream.close(host))?;
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_SUCCESS,
            Vec::new(),
        ))
    }

    /// GetStreamState (2): a u32, 0 closed or stopped by a fault, 1 open,
    /// 2 engaged.
    fn get_state(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let state = self.with_stream(context, |stream, _| stream.state())?;
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_SUCCESS,
            state.to_le_bytes().to_vec(),
        ))
    }

    /// GetStreamGain (3): an f32, 1 after OpenStream.
    fn get_gain(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let gain = self.with_stream(context, |stream, _| stream.gain)?;
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_SUCCESS,
            gain.to_bits().to_le_bytes().to_vec(),
        ))
    }

    /// SetStreamGain (4): takes an f32 gain, 4 bytes that Lichii skips, and
    /// an s64 ramp in nanoseconds, and gives the result of
    /// `Stream::set_gain`.
    fn set_gain(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let (Some(gain), Some(ramp_ns)) = (
            request.bytes::<4>(0).map(f32::from_le_bytes),
            request.bytes::<8>(8).map(i64::from_le_bytes),
        ) else {
            return Err(short_input(&call, request, 16));
        };
        let result = self.with_stream(context, |stream, _| stream.set_gain(gain, ramp_ns))?;
        Ok(lichii_reply(context, &call, result, Vec::new()))
    }

    /// AcquireStreamStateChangeEvent (5): a copy handle of the event that
    /// comes when the state changes.
    fn acquire_state_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let event = self.with_stream(context, |stream, _| stream.state_event)?;
        let mut reply = lichii_reply(context, &call::<Self>(request), RESULT_SUCCESS, Vec::new());
        reply.copy_handles = vec![context.event_handle(event)?];
        Ok(reply)
    }

    /// ReleaseStreamStateChangeEvent (6): success, with no other effect, as
    /// in Lichii. RenameStream (12), with a name in a buffer, is the same.
    fn succeed(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_SUCCESS,
            Vec::new(),
        ))
    }

    /// AcquireStreamDataEvent (7): takes a u32 mode and an s32 threshold,
    /// and gives the result of `Stream::set_notification` and, on success,
    /// a copy handle of the data event.
    fn acquire_data_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let (Some(mode), Some(threshold)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<4>(4).map(i32::from_le_bytes),
        ) else {
            return Err(short_input(&call, request, 8));
        };
        let (result, event) = self.with_stream(context, |stream, host| {
            (
                stream.set_notification(mode, threshold, host),
                stream.data_event,
            )
        })?;
        let mut reply = lichii_reply(context, &call, result, Vec::new());
        if result == RESULT_SUCCESS {
            reply.copy_handles = vec![context.event_handle(event)?];
        }
        Ok(reply)
    }

    /// ReleaseStreamDataEvent (8): turns the data notification off, and
    /// gives the result.
    fn release_data_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let result = self.with_stream(context, |stream, host| {
            stream.set_notification(NOTIFY_OFF, 0, host)
        })?;
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            result,
            Vec::new(),
        ))
    }

    /// ClockStream (9) and PrimeStream (10): Lichii gives NotSupported.
    fn not_supported(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        Ok(lichii_reply(
            context,
            &call::<Self>(request),
            RESULT_NOT_SUPPORTED,
            Vec::new(),
        ))
    }

    /// PurgeStream (11): takes a u32 frame count, and gives the result of
    /// `Stream::purge` and the u32 count of purged frames.
    fn purge(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = call::<Self>(request);
        let frames = input_u32(&call, request, 0)?;
        let (result, purged) =
            self.with_stream(context, |stream, host| stream.purge(frames, host))?;
        Ok(lichii_reply(
            context,
            &call,
            result,
            purged.to_le_bytes().to_vec(),
        ))
    }
}

impl Service for StreamSession {
    const NAME: &'static str = "sysmix::IExternalStreamSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "OpenStream (Lichii's name)",
            handler: StreamSession::open_stream,
        },
        Command {
            id: 1,
            name: "CloseStream (Lichii's name)",
            handler: StreamSession::close_stream,
        },
        Command {
            id: 2,
            name: "GetStreamState (Lichii's name)",
            handler: StreamSession::get_state,
        },
        Command {
            id: 3,
            name: "GetStreamGain (Lichii's name)",
            handler: StreamSession::get_gain,
        },
        Command {
            id: 4,
            name: "SetStreamGain (Lichii's name)",
            handler: StreamSession::set_gain,
        },
        Command {
            id: 5,
            name: "AcquireStreamStateChangeEvent (Lichii's name)",
            handler: StreamSession::acquire_state_event,
        },
        Command {
            id: 6,
            name: "ReleaseStreamStateChangeEvent (Lichii's name)",
            handler: StreamSession::succeed,
        },
        Command {
            id: 7,
            name: "AcquireStreamDataEvent (Lichii's name)",
            handler: StreamSession::acquire_data_event,
        },
        Command {
            id: 8,
            name: "ReleaseStreamDataEvent (Lichii's name)",
            handler: StreamSession::release_data_event,
        },
        Command {
            id: 9,
            name: "ClockStream (Lichii's name)",
            handler: StreamSession::not_supported,
        },
        Command {
            id: 10,
            name: "PrimeStream (Lichii's name)",
            handler: StreamSession::not_supported,
        },
        Command {
            id: 11,
            name: "PurgeStream (Lichii's name)",
            handler: StreamSession::purge,
        },
        Command {
            id: 12,
            name: "RenameStream (Lichii's name)",
            handler: StreamSession::succeed,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

    /// The memory of the ring of the tests.
    const RING: u64 = 0x10_0000;
    const RING_SIZE: u64 = 0x8000;
    /// A buffer of stream IDs.
    const IDS: u64 = 0x20_0000;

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

    /// A context with the memory of a ring whose cursors are `read` and
    /// `write`, and a buffer of stream IDs.
    fn context(read: u32, write: u32) -> TestContext {
        let mut context = TestContext::with_region(RING, vec![0; RING_SIZE as usize]);
        context.regions.push((IDS, vec![0; 0x10]));
        set_cursor(&mut context, READ_CURSOR, read);
        set_cursor(&mut context, WRITE_CURSOR, write);
        context
    }

    fn cursor(context: &mut TestContext, offset: u64) -> u32 {
        let mut bytes = [0; 4];
        context.read(RING + offset, &mut bytes).unwrap();
        u32::from_le_bytes(bytes)
    }

    fn set_cursor(context: &mut TestContext, offset: u64, value: u32) {
        context.write(RING + offset, &value.to_le_bytes()).unwrap();
    }

    /// The input of CreateStream.
    fn create_input(device: u32, flags: u32, address: u64, size: u64) -> Vec<u8> {
        let mut data = words(&[device, flags]);
        let applet_resource_user_id = 0x77_u64;
        for value in [applet_resource_user_id, address, size] {
            data.extend(value.to_le_bytes());
        }
        data
    }

    /// Creates a stream of `direction` on the ring of the tests, and gives
    /// its session.
    fn create(
        context: &mut TestContext,
        streams: &Streams,
        direction: Direction,
    ) -> Box<dyn Session> {
        let mut session = UserSession {
            streams: streams.clone(),
        };
        let input = create_input(direction.id(), direction.creation_flags(), RING, RING_SIZE);
        let reply = Session::invoke(&mut session, context, &request(1, input)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        context.objects.pop().unwrap()
    }

    /// Calls `command` of `session`, and checks that the call writes one
    /// warning.
    fn call(
        session: &mut Box<dyn Session>,
        context: &mut TestContext,
        command: u32,
        data: Vec<u8>,
    ) -> Reply {
        let warnings = context.warnings.len();
        let reply = session.invoke(context, &request(command, data)).unwrap();
        assert_eq!(context.warnings.len(), warnings + 1, "command {command}");
        let start = format!(
            "{} {command} has no public documentation",
            session.service_name()
        );
        assert!(context.warnings[warnings].starts_with(&start));
        reply
    }

    fn state(stream: &mut Box<dyn Session>, context: &mut TestContext) -> u32 {
        let reply = call(stream, context, 2, Vec::new());
        u32::from_le_bytes(reply.data.try_into().unwrap())
    }

    /// The input of OpenStream: `sample_type`, `channels`, 48 kHz and
    /// `frames`.
    fn format(sample_type: u32, channels: u32, frames: u32) -> Vec<u8> {
        words(&[sample_type, channels, SAMPLE_RATE, frames, 0, 0])
    }

    /// The events of the first stream of a test context.
    const STATE_EVENT: EventId = EventId(0);
    const DATA_EVENT: EventId = EventId(1);

    fn signaled(context: &mut TestContext, event: EventId) -> bool {
        std::mem::take(&mut context.events[event.0 as usize])
    }

    #[test]
    fn a_block_is_the_frames_of_an_audio_frame_period() {
        assert_eq!(BLOCK_FRAMES, 240);
        assert_eq!(
            u128::from(BLOCK_FRAMES) * 1_000_000 / u128::from(SAMPLE_RATE),
            AUDIO_FRAME_PERIOD.as_micros()
        );
    }

    #[test]
    fn audsmx_u_opens_a_user_session_for_the_current_process() {
        let mut context = TestContext::default();
        let mut manager: Box<dyn Session> = Box::new(UserSessionManager {
            streams: Streams::default(),
        });
        let open = |handles: Vec<u32>| Request {
            copy_handles: handles,
            ..request(0, words(&[1, 0, 0, 0]))
        };
        let reply = manager
            .invoke(&mut context, &open(vec![CURRENT_PROCESS_HANDLE]))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.objects[0].service_name(), "sysmix::IUserSession");
        let reply = manager.invoke(&mut context, &open(vec![0x1234])).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_INVALID_HANDLE));
        assert_eq!(context.objects.len(), 1);
        assert_eq!(context.warnings.len(), 2);
        assert!(context.warnings[1].contains("the result 0xc0099"));
        let error = manager.invoke(&mut context, &request(1, Vec::new()));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented audsmx:u command 1"
        );
    }

    #[test]
    fn create_stream_checks_the_device_the_flags_and_the_memory() {
        let mut context = context(0, 0);
        let mut session: Box<dyn Session> = Box::new(UserSession {
            streams: Streams::default(),
        });
        let mut create = |context: &mut TestContext, device, flags, address, size| {
            call(
                &mut session,
                context,
                1,
                create_input(device, flags, address, size),
            )
        };
        let reply = create(&mut context, 1, 0x24, RING, RING_SIZE);
        assert_eq!(reply.data, 1_u32.to_le_bytes());
        let reply = create(&mut context, 2, 2, RING, RING_SIZE);
        assert_eq!(reply.data, 2_u32.to_le_bytes());
        assert_eq!(
            context.objects[1].service_name(),
            "sysmix::IExternalStreamSession"
        );
        let failures = [
            (3, 0x24, RING, RING_SIZE, RESULT_INVALID_ARGUMENT),
            (1, 2, RING, RING_SIZE, RESULT_NOT_SUPPORTED),
            (2, 0x24, RING, RING_SIZE, RESULT_NOT_SUPPORTED),
            (1, 0x24, RING + 0x10, RING_SIZE, RESULT_INVALID_ADDRESS_INFO),
            (1, 0x24, RING, 0x1000, RESULT_INVALID_ADDRESS_INFO),
            (1, 0x24, RING, 0x2800, RESULT_INVALID_ADDRESS_INFO),
            (1, 0x24, 0, 0x2000, RESULT_INVALID_ADDRESS_INFO),
            // One page more than the test memory.
            (
                1,
                0x24,
                RING,
                RING_SIZE + 0x1000,
                RESULT_INVALID_ADDRESS_INFO,
            ),
            (
                1,
                0x24,
                u64::MAX - 0xfff,
                0x2000,
                RESULT_INVALID_ADDRESS_INFO,
            ),
        ];
        for (device, flags, address, size, result) in failures {
            let reply = create(&mut context, device, flags, address, size);
            assert_eq!(reply, Reply::with_result(result), "{device} {flags:#x}");
        }
        assert_eq!(context.objects.len(), 2);
        let error = session.invoke(&mut context, &request(1, vec![0; 8]));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: sysmix::IUserSession 1 with 8 bytes of input, not 32"
        );
        let error = session.invoke(&mut context, &request(0, Vec::new()));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented sysmix::IUserSession command 0"
        );
    }

    #[test]
    fn a_stream_opens_and_gives_its_state_and_gain() {
        let mut context = context(0, 0);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        assert_eq!(state(&mut stream, &mut context), STATE_CLOSED);
        let failures = [
            (format(SAMPLE_PCM_FLOAT, 1, 2048), RESULT_NOT_SUPPORTED),
            (format(3, 2, 2048), RESULT_NOT_SUPPORTED),
            (words(&[5, 2, 44_100, 2048, 0, 0]), RESULT_NOT_SUPPORTED),
            (words(&[5, 2, 48_000, 2048, 1, 0]), RESULT_NOT_SUPPORTED),
            (words(&[5, 2, 48_000, 2048, 0, 1]), RESULT_NOT_SUPPORTED),
            (format(SAMPLE_PCM_FLOAT, 2, 0), RESULT_INVALID_ARGUMENT),
            (
                format(SAMPLE_PCM_FLOAT, 6, 0x1000),
                RESULT_INSUFFICIENT_BUFFER,
            ),
        ];
        for (index, (input, result)) in failures.into_iter().enumerate() {
            let reply = call(&mut stream, &mut context, 0, input);
            assert_eq!(reply, Reply::with_result(result), "case {index}");
        }
        assert!(!signaled(&mut context, STATE_EVENT));
        let reply = call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(signaled(&mut context, STATE_EVENT));
        let reply = call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        assert_eq!(reply, Reply::with_result(RESULT_OPERATION_FAILED));
        assert_eq!(state(&mut stream, &mut context), STATE_OPEN);

        let gain = |stream: &mut Box<dyn Session>, context: &mut TestContext| {
            let reply = call(stream, context, 3, Vec::new());
            f32::from_le_bytes(reply.data.try_into().unwrap())
        };
        let set_gain = |gain: f32, ramp_ns: i64| {
            let mut data = words(&[gain.to_bits(), 0]);
            data.extend(ramp_ns.to_le_bytes());
            data
        };
        assert_eq!(gain(&mut stream, &mut context), 1.0);
        let reply = call(&mut stream, &mut context, 4, set_gain(0.5, 0));
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(gain(&mut stream, &mut context), 0.5);
        for (input, result) in [
            (set_gain(1.0, 1), RESULT_NOT_SUPPORTED),
            (set_gain(200.0, 0), RESULT_INVALID_ARGUMENT),
            (set_gain(f32::NAN, 0), RESULT_INVALID_ARGUMENT),
        ] {
            let reply = call(&mut stream, &mut context, 4, input);
            assert_eq!(reply, Reply::with_result(result));
        }
        assert_eq!(gain(&mut stream, &mut context), 0.5);

        let reply = call(&mut stream, &mut context, 5, Vec::new());
        assert_eq!(reply.copy_handles, [testing::event_handle(STATE_EVENT)]);
        for command in [6, 12] {
            let reply = call(&mut stream, &mut context, command, Vec::new());
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
        for command in [9, 10] {
            let reply = call(&mut stream, &mut context, command, vec![0; 8]);
            assert_eq!(reply, Reply::with_result(RESULT_NOT_SUPPORTED));
        }

        let mut host = Client(&mut context);
        assert_eq!(streams.set_engaged(1, true, &mut host), RESULT_SUCCESS);
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
        let reply = call(&mut stream, &mut context, 1, Vec::new());
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(state(&mut stream, &mut context), STATE_CLOSED);
        let mut host = Client(&mut context);
        assert_eq!(
            streams.set_engaged(1, true, &mut host),
            RESULT_OPERATION_FAILED
        );
        assert_eq!(streams.set_engaged(9, true, &mut host), RESULT_NOT_FOUND);

        let error = stream.invoke(&mut context, &request(13, Vec::new()));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented sysmix::IExternalStreamSession command 13"
        );
    }

    /// The data event in mode 2 follows the free frames of an output
    /// stream, engaged or not (Lichii tests/audio_core/nx2_sysmix.cpp,
    /// "sysmix mode2 event uses actual free frames even before
    /// engagement").
    #[test]
    fn the_data_event_follows_the_free_frames() {
        let mut context = context(0, 600);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        for (mode, threshold) in [(1, 1536), (2, -1), (2, 2049)] {
            let reply = call(
                &mut stream,
                &mut context,
                7,
                words(&[mode, threshold as u32]),
            );
            let result = if mode == 1 {
                RESULT_NOT_SUPPORTED
            } else {
                RESULT_INVALID_ARGUMENT
            };
            assert_eq!(reply, Reply::with_result(result));
        }
        let reply = call(&mut stream, &mut context, 7, words(&[2, 1536]));
        assert_eq!(reply.copy_handles, [testing::event_handle(DATA_EVENT)]);
        assert!(!signaled(&mut context, DATA_EVENT));
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, READ_CURSOR), 0);
        assert!(!signaled(&mut context, DATA_EVENT));
        streams.set_engaged(1, true, &mut Client(&mut context));
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, READ_CURSOR), BLOCK_FRAMES);
        assert!(signaled(&mut context, DATA_EVENT));
        // A stopped stream keeps the event.
        streams.set_engaged(1, false, &mut Client(&mut context));
        streams.pump(&mut Client(&mut context));
        assert!(signaled(&mut context, DATA_EVENT));
        let reply = call(&mut stream, &mut context, 8, Vec::new());
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        streams.pump(&mut Client(&mut context));
        assert!(!signaled(&mut context, DATA_EVENT));
    }

    /// An engaged output stream gives back one block of frames in each
    /// audio frame period, as the null sink of Lichii does
    /// (tests/audio_core/nx2_sysmix.cpp, "sysmix null output preserves PCM
    /// cadence and notification timing").
    #[test]
    fn an_output_stream_gives_back_a_block_each_audio_frame() {
        let mut context = context(0, 1440);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        call(&mut stream, &mut context, 7, words(&[2, 1100]));
        assert!(!signaled(&mut context, DATA_EVENT));
        streams.set_engaged(1, true, &mut Client(&mut context));
        for tick in 1..=6 {
            streams.pump(&mut Client(&mut context));
            assert_eq!(cursor(&mut context, READ_CURSOR), tick * BLOCK_FRAMES);
            // 608 frames are free at the start: the threshold comes after
            // the third period.
            assert_eq!(signaled(&mut context, DATA_EVENT), tick >= 3, "tick {tick}");
        }
        // An empty ring stays empty.
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, READ_CURSOR), 1440);
        // A short block is taken whole.
        set_cursor(&mut context, WRITE_CURSOR, 1540);
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, READ_CURSOR), 1540);
        // The frames wrap at the 2049 slots.
        set_cursor(&mut context, WRITE_CURSOR, 91);
        for read in [1780, 2020, 91] {
            streams.pump(&mut Client(&mut context));
            assert_eq!(cursor(&mut context, READ_CURSOR), read);
        }
        assert_eq!(cursor(&mut context, WRITE_CURSOR), 91);
        assert!(context.warnings.iter().all(|text| !text.contains("stops")));
    }

    /// An engaged input stream gets one block of silent frames in each
    /// audio frame period, while the ring has room.
    #[test]
    fn an_input_stream_captures_silence_each_audio_frame() {
        let mut context = context(500, 500);
        let payload = PAYLOAD as usize;
        context.regions[0].1[payload..].fill(0xaa);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Input);
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_INT16, 1, 1000),
        );
        call(&mut stream, &mut context, 7, words(&[2, 400]));
        assert_eq!(
            streams.attach(1, 1, &mut Client(&mut context)),
            RESULT_NOT_SUPPORTED
        );
        assert_eq!(
            streams.attach(1, 2, &mut Client(&mut context)),
            RESULT_SUCCESS
        );
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, WRITE_CURSOR), 740);
        assert!(!signaled(&mut context, DATA_EVENT));
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, WRITE_CURSOR), 980);
        assert!(signaled(&mut context, DATA_EVENT));
        // 21 frames to the end of the 1001 slots, then 219 at the start.
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, WRITE_CURSOR), 219);
        let frames = &context.regions[0].1[payload..];
        assert!(frames[..219 * 2].iter().all(|&byte| byte == 0));
        assert_eq!(frames[219 * 2..500 * 2], [0xaa; 281 * 2]);
        assert!(frames[500 * 2..1001 * 2].iter().all(|&byte| byte == 0));
        assert_eq!(cursor(&mut context, READ_CURSOR), 500);
        // A full ring gets no frames.
        set_cursor(&mut context, READ_CURSOR, 220);
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, WRITE_CURSOR), 219);
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
    }

    #[test]
    fn purge_moves_the_read_cursor() {
        let mut context = context(0, 1000);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        let reply = call(&mut stream, &mut context, 11, words(&[300]));
        assert_eq!(reply.result, RESULT_OPERATION_FAILED);
        assert_eq!(reply.data, 0_u32.to_le_bytes());
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        let reply = call(&mut stream, &mut context, 11, words(&[300]));
        assert_eq!(
            reply,
            Reply {
                data: 300_u32.to_le_bytes().to_vec(),
                ..Reply::default()
            }
        );
        assert_eq!(cursor(&mut context, READ_CURSOR), 300);
        let reply = call(&mut stream, &mut context, 11, words(&[0]));
        assert_eq!(reply.data, 700_u32.to_le_bytes());
        assert_eq!(cursor(&mut context, READ_CURSOR), 1000);
        // The pump takes the read cursor from where the purge left it.
        streams.set_engaged(1, true, &mut Client(&mut context));
        streams.pump(&mut Client(&mut context));
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
    }

    /// A program that moves the cursor of Smac stops the stream, as in
    /// Lichii.
    #[test]
    fn a_moved_cursor_stops_the_stream() {
        let mut context = context(0, 100);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_INT16, 2, 2048),
        );
        streams.set_engaged(1, true, &mut Client(&mut context));
        signaled(&mut context, STATE_EVENT);
        set_cursor(&mut context, READ_CURSOR, 7);
        let warnings = context.warnings.len();
        streams.pump(&mut Client(&mut context));
        assert!(signaled(&mut context, STATE_EVENT));
        assert_eq!(
            context.warnings[warnings],
            "sysmix stream 1: the program moved the cursor of Smac from 0 to 7; the stream \
             stops, as Lichii stops it (nx2_sysmix.cpp, Fault)"
        );
        assert_eq!(state(&mut stream, &mut context), STATE_CLOSED);
        streams.pump(&mut Client(&mut context));
        assert_eq!(cursor(&mut context, READ_CURSOR), 7);
        assert_eq!(
            streams.set_engaged(1, true, &mut Client(&mut context)),
            RESULT_OPERATION_FAILED
        );
        call(&mut stream, &mut context, 1, Vec::new());
        let reply = call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_INT16, 2, 2048),
        );
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(state(&mut stream, &mut context), STATE_OPEN);
    }

    #[test]
    fn engage_streams_takes_ids_from_a_buffer() {
        let mut context = context(0, 0);
        let streams = Streams::default();
        let mut stream = create(&mut context, &streams, Direction::Output);
        call(
            &mut stream,
            &mut context,
            0,
            format(SAMPLE_PCM_FLOAT, 2, 2048),
        );
        let mut session: Box<dyn Session> = Box::new(UserSession {
            streams: streams.clone(),
        });
        context.write(IDS, &words(&[1, 9])).unwrap();
        let mut set = |context: &mut TestContext, command, size| {
            let request = Request {
                sends: vec![Buffer { address: IDS, size }],
                ..request(command, Vec::new())
            };
            let warnings = context.warnings.len();
            let reply = session.invoke(context, &request).unwrap();
            assert_eq!(context.warnings.len(), warnings + 1);
            reply.result
        };
        assert_eq!(set(&mut context, 2, 4), RESULT_SUCCESS);
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
        assert_eq!(set(&mut context, 3, 4), RESULT_SUCCESS);
        assert_eq!(state(&mut stream, &mut context), STATE_OPEN);
        assert_eq!(set(&mut context, 2, 8), RESULT_NOT_FOUND);
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
        assert_eq!(set(&mut context, 3, 6), RESULT_INVALID_ARGUMENT);
        assert_eq!(state(&mut stream, &mut context), STATE_ENGAGED);
        assert_eq!(set(&mut context, 3, 0), RESULT_SUCCESS);
    }

    #[test]
    fn a_closed_stream_session_leaves_the_list() {
        let mut context = context(0, 0);
        let streams = Streams::default();
        let stream = create(&mut context, &streams, Direction::Output);
        assert_eq!(streams.lock().streams.len(), 1);
        drop(stream);
        assert!(streams.lock().streams.is_empty());
        assert_eq!(
            streams.set_engaged(1, true, &mut Client(&mut context)),
            RESULT_NOT_FOUND
        );
    }
}

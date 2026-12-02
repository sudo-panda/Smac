// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The log manager, "lm": programs send it their log messages. Smac adds
//! the text of each message to the debug output of the process, after
//! "lm: ", where svcOutputDebugString also writes.
//!
//! The commands, the packet layout, the flags and the chunk keys are those
//! of Ryujinx (src/Ryujinx.Horizon/LogManager/Ipc/LogService.cs and
//! LmLogger.cs, and Sdk/Lm/LogPacketHeader.cs, LogPacketFlags.cs and
//! LogDataChunkKey.cs).

use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// The size of LogPacketHeader: the process ID and the thread ID (u64
/// each), the flags, a padding byte, the severity and the verbosity (u8
/// each), and the payload size (u32).
const HEADER_SIZE: usize = 0x18;
const FLAGS_OFFSET: usize = 0x10;
const PAYLOAD_SIZE_OFFSET: usize = 0x14;

/// LogPacketFlags IsHead and IsTail: the first and the last packet of a
/// message.
const IS_HEAD: u8 = 1 << 0;
const IS_TAIL: u8 = 1 << 1;

/// LogDataChunkKey Message: the text of the message.
const KEY_MESSAGE: u64 = 2;

/// A message ends at this length even if no tail packet comes, as in
/// Ryujinx (LmLogger.cs, MessageLengthLimit).
const MESSAGE_LIMIT: usize = 5000;

/// The largest packet that Smac reads. Smac makes it an error instead of
/// reading a buffer of any size.
const PACKET_LIMIT: u64 = 0x10000;

/// The prefix of the messages in the debug output.
pub const DEBUG_PREFIX: &str = "lm: ";

/// lm (ILogService).
#[derive(Default)]
pub struct Lm;

impl Lm {
    /// OpenLogger: takes the process ID of the client, and gives an
    /// ILogger.
    fn open_logger(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(Logger::default()));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for Lm {
    const NAME: &'static str = "lm";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "OpenLogger",
        handler: Lm::open_logger,
    }];
}

/// The ILogger of lm. A message can come in several packets: the logger
/// keeps its text until the tail packet.
#[derive(Default)]
pub struct Logger {
    message: String,
}

impl Logger {
    /// Log: takes a packet in an auto-select send buffer (type 0x21).
    /// Ryujinx gives success for a packet whose size does not match its
    /// header and ignores it; so does Smac.
    fn log(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let buffer = auto_select(&request.sends, &request.pointers, 0)
            .ok_or_else(|| Error::Unsupported("lm Log without a buffer".to_string()))?;
        if buffer.size > PACKET_LIMIT {
            return Err(Error::Unsupported(format!(
                "lm Log of a packet of {:#x} bytes",
                buffer.size
            )));
        }
        let mut packet = vec![0; buffer.size as usize];
        context.read(buffer.address, &mut packet)?;
        if let Some(text) = self.add_packet(&packet) {
            context.debug_text(format!("{DEBUG_PREFIX}{text}"));
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetDestination ([3.0.0+]): takes the destinations (u32). Smac writes
    /// every message to the debug output, whatever the destination.
    fn set_destination(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Adds the text of `packet` to the message. Gives the message when it
    /// ends and has text.
    fn add_packet(&mut self, packet: &[u8]) -> Option<String> {
        let header = packet.get(..HEADER_SIZE)?;
        let payload_size = u32::from_le_bytes(
            header[PAYLOAD_SIZE_OFFSET..PAYLOAD_SIZE_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        if packet.len() - HEADER_SIZE != payload_size as usize {
            return None;
        }
        let flags = header[FLAGS_OFFSET];
        if flags & IS_HEAD != 0 {
            self.message.clear();
        }
        for (key, data) in chunks(&packet[HEADER_SIZE..]) {
            if key == KEY_MESSAGE {
                self.message.push_str(&String::from_utf8_lossy(data));
            }
        }
        if flags & IS_TAIL == 0 && self.message.len() < MESSAGE_LIMIT {
            return None;
        }
        let text = self.message.trim_end().to_string();
        self.message.clear();
        (!text.is_empty()).then_some(text)
    }
}

impl Service for Logger {
    const NAME: &'static str = "ILogger";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Log",
            handler: Logger::log,
        },
        Command {
            id: 1,
            name: "SetDestination",
            handler: Logger::set_destination,
        },
    ];
}

/// The chunks of a payload: each is a ULEB128 key, a ULEB128 size and the
/// data. The chunks end at the first one that does not fit.
fn chunks(mut payload: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let key = uleb128(&mut payload)?;
        let size = usize::try_from(uleb128(&mut payload)?).ok()?;
        let data = payload.get(..size)?;
        payload = &payload[size..];
        Some((key, data))
    })
}

/// Reads a ULEB128 value from the start of `bytes`, and moves `bytes` past
/// it. `None` if the value does not end or does not fit in a u64.
fn uleb128(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        let bits = u64::from(byte & 0x7f);
        let shift = 7 * i as u32;
        if shift >= 64 || (bits << shift) >> shift != bits {
            return None;
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            *bytes = &bytes[i + 1..];
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    /// `value` in ULEB128.
    fn uleb128_bytes(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                bytes.push(byte);
                return bytes;
            }
            bytes.push(byte | 0x80);
        }
    }

    /// A packet with `flags` and the chunks of `chunks`, each a key and
    /// its data.
    fn packet(flags: u8, chunks: &[(u64, &[u8])]) -> Vec<u8> {
        let mut payload = Vec::new();
        for &(key, data) in chunks {
            payload.extend(uleb128_bytes(key));
            payload.extend(uleb128_bytes(data.len() as u64));
            payload.extend(data);
        }
        let mut packet = vec![0; HEADER_SIZE];
        packet[FLAGS_OFFSET] = flags;
        packet[PAYLOAD_SIZE_OFFSET..PAYLOAD_SIZE_OFFSET + 4]
            .copy_from_slice(&(payload.len() as u32).to_le_bytes());
        packet.extend(payload);
        packet
    }

    /// A Log request with the packet at `address` in a send buffer.
    fn log_request(address: u64, size: usize) -> Request {
        Request {
            message_type: 4,
            command: 0,
            sends: vec![Buffer {
                address,
                size: size as u64,
            }],
            ..Request::default()
        }
    }

    #[test]
    fn open_logger_gives_a_logger() {
        let mut context = TestContext::default();
        let mut lm = Lm;
        let reply = Session::invoke(&mut lm, &mut context, &Request::default()).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(context.objects.len(), 1);
        assert_eq!(context.objects[0].service_name(), "ILogger");
    }

    #[test]
    fn a_message_in_one_packet_goes_to_the_debug_output() {
        // Chunks: Line (3), Message (2), Filename (4).
        let packet = packet(
            IS_HEAD | IS_TAIL,
            &[(3, &[7, 0, 0, 0]), (2, b"Hello, lm\n"), (4, b"main.cpp")],
        );
        let mut context = TestContext::with_region(0x1000, packet.clone());
        let mut logger = Logger::default();
        let reply = Session::invoke(
            &mut logger,
            &mut context,
            &log_request(0x1000, packet.len()),
        )
        .unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(context.texts, ["lm: Hello, lm"]);
    }

    #[test]
    fn a_message_in_several_packets_goes_out_at_the_tail() {
        let mut logger = Logger::default();
        assert_eq!(logger.add_packet(&packet(IS_HEAD, &[(2, b"one, ")])), None);
        assert_eq!(logger.add_packet(&packet(0, &[(2, b"two, ")])), None);
        assert_eq!(
            logger.add_packet(&packet(IS_TAIL, &[(2, b"three")])),
            Some("one, two, three".to_string())
        );
        // A head packet drops the text of a message that did not end.
        logger.add_packet(&packet(IS_HEAD, &[(2, b"lost")]));
        assert_eq!(
            logger.add_packet(&packet(IS_HEAD | IS_TAIL, &[(2, b"new")])),
            Some("new".to_string())
        );
    }

    #[test]
    fn packets_without_text_or_with_a_wrong_size_give_nothing() {
        let mut logger = Logger::default();
        assert_eq!(
            logger.add_packet(&packet(IS_HEAD | IS_TAIL, &[(3, &[1])])),
            None
        );
        let mut long = packet(IS_HEAD | IS_TAIL, &[(2, b"text")]);
        long.push(0);
        assert_eq!(logger.add_packet(&long), None);
        assert_eq!(logger.add_packet(&[0; 4]), None);
    }

    #[test]
    fn a_chunk_that_does_not_fit_ends_the_payload() {
        // The second chunk says 9 bytes and has 2.
        let mut payload = vec![2, 2, b'o', b'k', 2, 9, b'n', b'o'];
        assert_eq!(chunks(&payload).collect::<Vec<_>>(), [(2, &b"ok"[..])]);
        // A size that does not end.
        payload.truncate(4);
        payload.extend([2, 0x80]);
        assert_eq!(chunks(&payload).count(), 1);
    }

    #[test]
    fn uleb128_reads_several_bytes() {
        let mut bytes = &[0xe5, 0x8e, 0x26, 0x01][..];
        assert_eq!(uleb128(&mut bytes), Some(624_485));
        assert_eq!(bytes, [0x01]);
        // Ten bytes of 0xff do not fit in a u64.
        let mut long = &[0xff; 10][..];
        assert_eq!(uleb128(&mut long), None);
    }

    #[test]
    fn a_long_message_ends_at_the_limit() {
        let mut logger = Logger::default();
        let text = vec![b'a'; 200];
        let mut out = None;
        for _ in 0..MESSAGE_LIMIT / 200 {
            out = logger.add_packet(&packet(0, &[(2, &text)]));
        }
        assert_eq!(out.map(|text| text.len()), Some(MESSAGE_LIMIT));
    }

    #[test]
    fn a_log_without_a_buffer_or_with_a_large_one_is_an_error() {
        let mut context = TestContext::default();
        let mut logger = Logger::default();
        let error = Session::invoke(&mut logger, &mut context, &Request::default()).unwrap_err();
        assert_eq!(error.to_string(), "unsupported: lm Log without a buffer");
        let large = log_request(0x1000, 0x10001);
        let error = Session::invoke(&mut logger, &mut context, &large).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: lm Log of a packet of 0x10001 bytes"
        );
    }
}

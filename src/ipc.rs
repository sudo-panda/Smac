// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! IPC messages: HIPC, and CMIF in its raw data.
//!
//! A message is the first `MESSAGE_SIZE` bytes of the thread-local
//! region. The layout comes from the Switchbrew HIPC page: HeaderData,
//! then the optional special header, process ID and handles, the buffer
//! descriptors, and the raw data. The CMIF header starts at the first
//! 16-byte aligned offset in the raw data, from the start of the message
//! (cmifGetAlignedDataStart in libnx nx/include/switch/sf/cmif.h).

use std::fmt;

/// The size of an IPC message in the thread-local region.
pub const MESSAGE_SIZE: usize = 0x100;

/// MessageType values from the Switchbrew HIPC page. libnx names them
/// CmifCommandType (cmif.h).
pub const TYPE_CLOSE: u16 = 2;
pub const TYPE_REQUEST: u16 = 4;
pub const TYPE_CONTROL: u16 = 5;
pub const TYPE_REQUEST_WITH_CONTEXT: u16 = 6;
pub const TYPE_CONTROL_WITH_CONTEXT: u16 = 7;

/// "SFCI" and "SFCO": the CmifInHeader and CmifOutHeader signatures.
const CMIF_IN_MAGIC: u32 = u32::from_le_bytes(*b"SFCI");
const CMIF_OUT_MAGIC: u32 = u32::from_le_bytes(*b"SFCO");
const CMIF_HEADER_SIZE: usize = 0x10;

/// The size of a pointer (X) descriptor, and of a send (A), receive (B)
/// or exchange (W) descriptor.
const POINTER_SIZE: usize = 8;
const MAP_SIZE: usize = 12;

/// A request that a client sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub message_type: u16,
    /// The process ID, if the client asked the kernel to send it.
    pub pid: Option<u64>,
    pub copy_handles: Vec<u32>,
    pub move_handles: Vec<u32>,
    /// The number of buffer descriptors: pointer (X), send (A), receive
    /// (B), exchange (W) and receive list (C).
    pub buffers: [usize; 5],
    /// The CMIF method ID, for a request or a control message.
    pub command: u32,
    /// The CMIF input parameters: the raw data after the CMIF header.
    pub data: Vec<u8>,
}

impl Request {
    /// The `N` bytes at `offset` in the input parameters, or `None` if the
    /// parameters are shorter.
    pub fn bytes<const N: usize>(&self, offset: usize) -> Option<[u8; N]> {
        self.data.get(offset..offset + N)?.try_into().ok()
    }
}

/// Why a message cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageError {
    /// The headers and descriptors pass the end of the message.
    TooLong,
    /// A message type that Smac does not handle.
    UnsupportedType(u16),
    /// The raw data has no "SFCI" CMIF header.
    NoCmifHeader,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MessageError::TooLong => {
                write!(f, "the IPC message is longer than {MESSAGE_SIZE:#x} bytes")
            }
            MessageError::UnsupportedType(message_type) => {
                write!(f, "IPC message type {message_type}")
            }
            MessageError::NoCmifHeader => write!(f, "the IPC message has no CMIF header"),
        }
    }
}

/// Reads the request in `message`. `pid` is the process ID that the kernel
/// gives a request that asks for it.
pub fn parse_request(message: &[u8; MESSAGE_SIZE], pid: u64) -> Result<Request, MessageError> {
    let word = |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
    let header0 = word(0);
    let header1 = word(4);
    let message_type = header0 as u16;
    let field = |value: u32, shift: u32, bits: u32| ((value >> shift) & ((1 << bits) - 1)) as usize;
    let buffers = [
        field(header0, 16, 4),
        field(header0, 20, 4),
        field(header0, 24, 4),
        field(header0, 28, 4),
        field(header1, 10, 4),
    ];
    let raw_words = field(header1, 0, 10);
    let has_special = header1 >> 31 != 0;
    let mut offset = 8;
    let mut request = Request {
        message_type,
        pid: None,
        copy_handles: Vec::new(),
        move_handles: Vec::new(),
        buffers,
        command: 0,
        data: Vec::new(),
    };
    if has_special {
        let special = word(offset);
        offset += 4;
        if special & 1 != 0 {
            offset += 8;
            request.pid = Some(pid);
        }
        let copies = field(special, 1, 4);
        let moves = field(special, 5, 4);
        if offset + 4 * (copies + moves) > MESSAGE_SIZE {
            return Err(MessageError::TooLong);
        }
        for _ in 0..copies {
            request.copy_handles.push(word(offset));
            offset += 4;
        }
        for _ in 0..moves {
            request.move_handles.push(word(offset));
            offset += 4;
        }
    }
    offset += POINTER_SIZE * buffers[0] + MAP_SIZE * (buffers[1] + buffers[2] + buffers[3]);
    let raw_end = offset + 4 * raw_words;
    if raw_end > MESSAGE_SIZE {
        return Err(MessageError::TooLong);
    }
    match message_type {
        TYPE_CLOSE => Ok(request),
        TYPE_REQUEST | TYPE_CONTROL | TYPE_REQUEST_WITH_CONTEXT | TYPE_CONTROL_WITH_CONTEXT => {
            let cmif = offset.next_multiple_of(16);
            if cmif + CMIF_HEADER_SIZE > raw_end || word(cmif) != CMIF_IN_MAGIC {
                return Err(MessageError::NoCmifHeader);
            }
            request.command = word(cmif + 8);
            request.data = message[cmif + CMIF_HEADER_SIZE..raw_end].to_vec();
            Ok(request)
        }
        other => Err(MessageError::UnsupportedType(other)),
    }
}

/// A reply to a request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    /// The Result code in the CMIF header.
    pub result: u32,
    /// The output values after the CMIF header.
    pub data: Vec<u8>,
    pub copy_handles: Vec<u32>,
    pub move_handles: Vec<u32>,
}

impl Reply {
    /// A reply with `result` and no output.
    pub fn with_result(result: u32) -> Reply {
        Reply {
            result,
            ..Reply::default()
        }
    }
}

/// The message for `reply`: HeaderData with type 0, the special header and
/// the handles if there are handles, and the raw data with the CMIF
/// header. The raw data has 0x10 bytes of padding in all, before and after
/// the CMIF header, as the Switchbrew HIPC page describes. Returns `None`
/// if the reply does not fit in a message.
pub fn reply_message(reply: &Reply) -> Option<[u8; MESSAGE_SIZE]> {
    let handles = reply.copy_handles.len() + reply.move_handles.len();
    let has_special = handles != 0;
    if reply.copy_handles.len() > 15 || reply.move_handles.len() > 15 {
        return None;
    }
    let raw_start = 8 + if has_special { 4 + 4 * handles } else { 0 };
    let raw_size = 0x10 + CMIF_HEADER_SIZE + reply.data.len();
    let raw_words = raw_size.div_ceil(4);
    if raw_start + 4 * raw_words > MESSAGE_SIZE {
        return None;
    }
    let mut message = [0; MESSAGE_SIZE];
    let mut put = |offset: usize, value: u32| {
        message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(0, 0);
    put(4, raw_words as u32 | (u32::from(has_special) << 31));
    let mut offset = 8;
    if has_special {
        let special =
            (reply.copy_handles.len() as u32) << 1 | (reply.move_handles.len() as u32) << 5;
        put(offset, special);
        offset += 4;
        for &handle in reply.copy_handles.iter().chain(&reply.move_handles) {
            put(offset, handle);
            offset += 4;
        }
    }
    let cmif = offset.next_multiple_of(16);
    put(cmif, CMIF_OUT_MAGIC);
    put(cmif + 8, reply.result);
    let data = cmif + CMIF_HEADER_SIZE;
    message[data..data + reply.data.len()].copy_from_slice(&reply.data);
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CMIF request as libnx cmifMakeRequest makes it, with
    /// `copy_handles` copy handles, the process ID if `send_pid`, and
    /// `data` as the input parameters.
    fn request(
        command: u32,
        send_pid: bool,
        copy_handles: &[u32],
        data: &[u8],
    ) -> [u8; MESSAGE_SIZE] {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        // cmifMakeRequest: 16 bytes for the alignment, the header and the
        // data, rounded up to words.
        let raw_words = ((16 + 16 + data.len()) as u32).div_ceil(4);
        let has_special = send_pid || !copy_handles.is_empty();
        put(0, TYPE_REQUEST as u32);
        put(4, raw_words | u32::from(has_special) << 31);
        let mut offset = 8;
        if has_special {
            put(
                offset,
                u32::from(send_pid) | (copy_handles.len() as u32) << 1,
            );
            offset += 4;
            if send_pid {
                offset += 8;
            }
            for &handle in copy_handles {
                put(offset, handle);
                offset += 4;
            }
        }
        let cmif = offset.next_multiple_of(16);
        put(cmif, u32::from_le_bytes(*b"SFCI"));
        put(cmif + 8, command);
        message[cmif + 16..cmif + 16 + data.len()].copy_from_slice(data);
        message
    }

    #[test]
    fn parses_a_cmif_request() {
        let name = u64::from_le_bytes(*b"set:sys\0").to_le_bytes();
        let request = parse_request(&request(1, false, &[], &name), 0x51).unwrap();
        assert_eq!(request.message_type, 4);
        assert_eq!(request.command, 1);
        assert_eq!(request.pid, None);
        assert_eq!(request.bytes::<8>(0), Some(*b"set:sys\0"));
        assert_eq!(request.bytes::<8>(16), None);
    }

    #[test]
    fn parses_the_process_id_and_handles() {
        let request = parse_request(&request(0, true, &[0x1234, 0x5678], &[0; 8]), 0x51).unwrap();
        // The kernel gives the process ID, not the placeholder.
        assert_eq!(request.pid, Some(0x51));
        assert_eq!(request.copy_handles, [0x1234, 0x5678]);
        assert_eq!(request.command, 0);
    }

    #[test]
    fn parses_a_close_message() {
        let mut message = [0; MESSAGE_SIZE];
        message[0] = 2;
        let request = parse_request(&message, 0x51).unwrap();
        assert_eq!(request.message_type, TYPE_CLOSE);
    }

    #[test]
    fn counts_the_buffer_descriptors() {
        let mut message = request(5, false, &[], &[]);
        // One X, two A, one B and one C descriptor. The raw data moves
        // after the descriptors.
        let header0 = 4 | 1 << 16 | 2 << 20 | 1 << 24;
        let raw_words = 8;
        let header1 = raw_words | 1 << 10;
        message.fill(0);
        message[0..4].copy_from_slice(&(header0 as u32).to_le_bytes());
        message[4..8].copy_from_slice(&(header1 as u32).to_le_bytes());
        let raw: usize = 8 + 8 + 3 * 12;
        let cmif = raw.next_multiple_of(16);
        message[cmif..cmif + 4].copy_from_slice(b"SFCI");
        message[cmif + 8] = 5;
        let request = parse_request(&message, 0x51).unwrap();
        assert_eq!(request.buffers, [1, 2, 1, 0, 1]);
        assert_eq!(request.command, 5);
    }

    #[test]
    fn errors() {
        let mut message = request(1, false, &[], &[]);
        message[0] = 1;
        assert_eq!(
            parse_request(&message, 0),
            Err(MessageError::UnsupportedType(1))
        );
        let mut message = request(1, false, &[], &[]);
        message[0x10] = b'X';
        assert_eq!(parse_request(&message, 0), Err(MessageError::NoCmifHeader));
        let mut message = request(1, false, &[], &[]);
        // 0x3ff raw words.
        message[4..6].copy_from_slice(&0x3ff_u16.to_le_bytes());
        assert_eq!(parse_request(&message, 0), Err(MessageError::TooLong));
    }

    /// Reads a reply the way libnx hipcParseResponse and cmifParseResponse
    /// do: the handles after the special header, then the CMIF header at
    /// the first 16-byte aligned offset of the raw data.
    #[test]
    fn reply_has_the_result_the_data_and_the_handles() {
        let reply = Reply {
            result: 0,
            data: vec![1, 2, 3, 4],
            copy_handles: vec![],
            move_handles: vec![0xabcd],
        };
        let message = reply_message(&reply).unwrap();
        let word =
            |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
        assert_eq!(word(0), 0);
        let header1 = word(4);
        assert_eq!(header1 >> 31, 1);
        // Padding, the CMIF header and the data: 0x24 bytes in 9 words.
        assert_eq!(header1 & 0x3ff, 9);
        // One move handle (bits 5-8), no process ID, no copy handle.
        assert_eq!(word(8), 1 << 5);
        assert_eq!(word(12), 0xabcd);
        assert_eq!(&message[16..20], b"SFCO");
        assert_eq!(word(24), 0);
        assert_eq!(message[32..36], [1, 2, 3, 4]);
    }

    #[test]
    fn reply_without_handles_has_no_special_header() {
        let message = reply_message(&Reply::with_result(0xe401)).unwrap();
        assert_eq!(message[4..8], [8, 0, 0, 0]);
        assert_eq!(&message[16..20], b"SFCO");
        assert_eq!(message[24..28], 0xe401_u32.to_le_bytes());
    }

    #[test]
    fn reply_that_does_not_fit_is_none() {
        let reply = Reply {
            data: vec![0; 0x100],
            ..Reply::default()
        };
        assert_eq!(reply_message(&reply), None);
    }
}

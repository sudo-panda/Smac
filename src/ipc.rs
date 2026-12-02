// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! IPC messages: HIPC, and CMIF or TIPC in its raw data.
//!
//! A message is the first `MESSAGE_SIZE` bytes of the thread-local
//! region. The layout comes from the Switchbrew HIPC page: HeaderData,
//! then the optional special header, process ID and handles, the buffer
//! descriptors, and the raw data. The CMIF header starts at the first
//! 16-byte aligned offset in the raw data, from the start of the message
//! (cmifGetAlignedDataStart in libnx nx/include/switch/sf/cmif.h).
//!
//! In a request to a domain, a CmifDomainMessageInHeader comes before the
//! CMIF header, and the input object IDs after the CMIF message. A reply
//! from a domain has a CmifDomainMessageOutHeader before the CMIF header,
//! and the output object IDs after the output values (Switchbrew HIPC
//! page, CmifDomain; libnx cmif.h, cmifMakeRequest and cmifParseResponse).
//!
//! A TIPC message has no CMIF header. The message type is the command ID
//! plus 16, and the raw data has the input parameters. Only the services
//! that say so take TIPC (`crate::service::Service::TIPC`). The reply has
//! the type of the request, and its raw data has the Result code and then
//! the output values (libnx nx/include/switch/sf/tipc.h, tipcMakeRequest
//! and tipcParseResponse; Ryujinx IpcMessage.cs, GetStreamTipc).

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

/// TipcCommandType_Close in libnx tipc.h, and the first TIPC command type:
/// command ID 0 (tipcMakeRequest adds 16 to the ID).
pub const TYPE_TIPC_CLOSE: u16 = 15;
pub const TYPE_TIPC_FIRST_COMMAND: u16 = 16;

/// "SFCI" and "SFCO": the CmifInHeader and CmifOutHeader signatures.
const CMIF_IN_MAGIC: u32 = u32::from_le_bytes(*b"SFCI");
const CMIF_OUT_MAGIC: u32 = u32::from_le_bytes(*b"SFCO");
const CMIF_HEADER_SIZE: usize = 0x10;
const DOMAIN_HEADER_SIZE: usize = 0x10;

/// CmifDomainRequestKind (Switchbrew HIPC page): a method of an object of
/// the domain, or the release of an object.
pub const DOMAIN_INVOKE: u8 = 1;
pub const DOMAIN_RELEASE: u8 = 2;

/// The size of a pointer (X) descriptor, of a send (A), receive (B) or
/// exchange (W) descriptor, and of a receive list (C) descriptor.
const POINTER_SIZE: usize = 8;
const MAP_SIZE: usize = 12;
const RECEIVE_LIST_SIZE: usize = 8;

/// A buffer of a request: `size` bytes at the guest virtual address
/// `address`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Buffer {
    pub address: u64,
    pub size: u64,
}

/// A request that a client sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub message_type: u16,
    /// The process ID, if the client asked the kernel to send it.
    pub pid: Option<u64>,
    pub copy_handles: Vec<u32>,
    pub move_handles: Vec<u32>,
    /// The pointer (X) buffers, in the order of their descriptors.
    pub pointers: Vec<Buffer>,
    /// The send (A), receive (B) and exchange (W) buffers.
    pub sends: Vec<Buffer>,
    pub receives: Vec<Buffer>,
    pub exchanges: Vec<Buffer>,
    /// The receive list (C) buffers.
    pub receive_list: Vec<Buffer>,
    /// The domain header of a request to a domain.
    pub domain: Option<DomainRequest>,
    /// The CMIF method ID, for a request or a control message, or the
    /// TIPC command ID.
    pub command: u32,
    /// The input parameters: the raw data after the CMIF header, or the raw
    /// data of a TIPC request.
    pub data: Vec<u8>,
}

/// The domain part of a request to a domain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DomainRequest {
    /// `DOMAIN_INVOKE` or `DOMAIN_RELEASE`.
    pub kind: u8,
    /// The object of the domain that the request is for.
    pub object: u32,
    /// The input object IDs.
    pub objects: Vec<u32>,
}

impl Request {
    /// True for a TIPC request or close message.
    pub fn is_tipc(&self) -> bool {
        self.message_type >= TYPE_TIPC_CLOSE
    }
    /// The `N` bytes at `offset` in the input parameters, or `None` if the
    /// parameters are shorter.
    pub fn bytes<const N: usize>(&self, offset: usize) -> Option<[u8; N]> {
        self.data.get(offset..offset + N)?.try_into().ok()
    }
}

/// Buffer `index` of an auto-select buffer pair: the map alias buffer of
/// `aliases`, or the pointer buffer of `pointers` if the map alias buffer
/// is empty (libnx cmif.h, SfBufferAttr_HipcAutoSelect, sends both).
pub fn auto_select(aliases: &[Buffer], pointers: &[Buffer], index: usize) -> Option<Buffer> {
    match aliases.get(index) {
        Some(buffer) if buffer.size != 0 => Some(*buffer),
        _ => pointers.get(index).copied(),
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
    /// A domain request kind that is not InvokeMethod or Release.
    UnsupportedDomainRequest(u8),
    /// The domain header gives more data than the raw data has.
    DomainTooLong,
    /// A TIPC message to a session that is a domain.
    TipcToDomain,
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
            MessageError::UnsupportedDomainRequest(kind) => {
                write!(f, "domain request kind {kind}")
            }
            MessageError::DomainTooLong => write!(
                f,
                "the domain header of the IPC message gives more data than the message has"
            ),
            MessageError::TipcToDomain => write!(f, "a TIPC message to a domain"),
        }
    }
}

/// Reads the request in `message`, to a domain if `domain`. `pid` is the
/// process ID that the kernel gives a request that asks for it. A control
/// message to a domain has no domain header.
pub fn parse_request(
    message: &[u8; MESSAGE_SIZE],
    pid: u64,
    domain: bool,
) -> Result<Request, MessageError> {
    let word = |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
    let header0 = word(0);
    let header1 = word(4);
    let message_type = header0 as u16;
    let field = |value: u32, shift: u32, bits: u32| ((value >> shift) & ((1 << bits) - 1)) as usize;
    let pointers = field(header0, 16, 4);
    let maps = [
        field(header0, 20, 4),
        field(header0, 24, 4),
        field(header0, 28, 4),
    ];
    let receive_list = receive_list_count(field(header1, 10, 4));
    let raw_words = field(header1, 0, 10);
    let has_special = header1 >> 31 != 0;
    let mut offset = 8;
    let mut request = Request {
        message_type,
        ..Request::default()
    };
    if has_special {
        let special = word(offset);
        offset += 4;
        if special & 1 != 0 {
            offset += 8;
            request.pid = Some(pid);
        }
        // At most 15 copy and 15 move handles: the handles end before 0x100.
        let copies = field(special, 1, 4);
        let moves = field(special, 5, 4);
        for _ in 0..copies {
            request.copy_handles.push(word(offset));
            offset += 4;
        }
        for _ in 0..moves {
            request.move_handles.push(word(offset));
            offset += 4;
        }
    }
    let raw_start = offset + POINTER_SIZE * pointers + MAP_SIZE * maps.iter().sum::<usize>();
    let raw_end = raw_start + 4 * raw_words;
    if raw_end + RECEIVE_LIST_SIZE * receive_list > MESSAGE_SIZE {
        return Err(MessageError::TooLong);
    }
    for _ in 0..pointers {
        request
            .pointers
            .push(pointer_buffer(word(offset), word(offset + 4)));
        offset += POINTER_SIZE;
    }
    for (count, list) in maps.into_iter().zip([
        &mut request.sends,
        &mut request.receives,
        &mut request.exchanges,
    ]) {
        for _ in 0..count {
            list.push(map_buffer(word(offset), word(offset + 4), word(offset + 8)));
            offset += MAP_SIZE;
        }
    }
    for i in 0..receive_list {
        let at = raw_end + RECEIVE_LIST_SIZE * i;
        request
            .receive_list
            .push(receive_list_buffer(word(at), word(at + 4)));
    }
    match message_type {
        TYPE_TIPC_CLOSE.. if domain => Err(MessageError::TipcToDomain),
        TYPE_CLOSE | TYPE_TIPC_CLOSE => Ok(request),
        TYPE_TIPC_FIRST_COMMAND.. => {
            request.command = u32::from(message_type - TYPE_TIPC_FIRST_COMMAND);
            request.data = message[raw_start..raw_end].to_vec();
            Ok(request)
        }
        TYPE_REQUEST | TYPE_REQUEST_WITH_CONTEXT if domain => {
            let start = raw_start.next_multiple_of(16);
            if start + DOMAIN_HEADER_SIZE > raw_end {
                return Err(MessageError::DomainTooLong);
            }
            // CmifDomainMessageInHeader: the kind, the input object count,
            // the size of the CMIF message and the object ID.
            let header = word(start);
            let kind = header as u8;
            let object_count = field(header, 8, 8);
            let cmif_size = field(header, 16, 16);
            let cmif = start + DOMAIN_HEADER_SIZE;
            let objects = cmif + cmif_size;
            if objects + 4 * object_count > raw_end {
                return Err(MessageError::DomainTooLong);
            }
            request.domain = Some(DomainRequest {
                kind,
                object: word(start + 4),
                objects: (0..object_count).map(|i| word(objects + 4 * i)).collect(),
            });
            match kind {
                DOMAIN_RELEASE => Ok(request),
                DOMAIN_INVOKE => {
                    read_cmif(message, cmif, objects, &mut request)?;
                    Ok(request)
                }
                other => Err(MessageError::UnsupportedDomainRequest(other)),
            }
        }
        TYPE_REQUEST | TYPE_CONTROL | TYPE_REQUEST_WITH_CONTEXT | TYPE_CONTROL_WITH_CONTEXT => {
            read_cmif(
                message,
                raw_start.next_multiple_of(16),
                raw_end,
                &mut request,
            )?;
            Ok(request)
        }
        other => Err(MessageError::UnsupportedType(other)),
    }
}

/// Reads the CMIF message at `cmif` that ends at `end`: the "SFCI" header
/// with the command, then the input parameters.
fn read_cmif(
    message: &[u8; MESSAGE_SIZE],
    cmif: usize,
    end: usize,
    request: &mut Request,
) -> Result<(), MessageError> {
    let word = |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
    if cmif + CMIF_HEADER_SIZE > end || word(cmif) != CMIF_IN_MAGIC {
        return Err(MessageError::NoCmifHeader);
    }
    request.command = word(cmif + 8);
    request.data = message[cmif + CMIF_HEADER_SIZE..end].to_vec();
    Ok(())
}

/// The buffer of a pointer (X) descriptor: HipcStaticDescriptor in libnx
/// nx/include/switch/sf/hipc.h, Pointer0Tag and Pointer1Tag on the
/// Switchbrew HIPC page. The address has bits 32 to 35 at bits 12 to 15
/// and bits 36 and up at bits 6 to 11, and the size is bits 16 to 31.
fn pointer_buffer(word0: u32, word1: u32) -> Buffer {
    let word0 = u64::from(word0);
    Buffer {
        address: u64::from(word1) | ((word0 >> 12) & 0xf) << 32 | ((word0 >> 6) & 0x3f) << 36,
        size: word0 >> 16,
    }
}

/// The buffer of a send, receive or exchange descriptor:
/// HipcBufferDescriptor in libnx hipc.h, Map0Tag to Map2Tag on the
/// Switchbrew HIPC page. The third word has the mode at bits 0 and 1,
/// address bits 36 and up at bits 2 to 23, size bits 32 to 35 at bits 24
/// to 27, and address bits 32 to 35 at bits 28 to 31.
fn map_buffer(size_low: u32, address_low: u32, word2: u32) -> Buffer {
    let word2 = u64::from(word2);
    Buffer {
        address: u64::from(address_low) | (word2 >> 28) << 32 | ((word2 >> 2) & 0x3f_ffff) << 36,
        size: u64::from(size_low) | ((word2 >> 24) & 0xf) << 32,
    }
}

/// The buffer of a receive list descriptor: HipcRecvListEntry in libnx
/// hipc.h, ReceiveList0Tag and ReceiveList1Tag on the Switchbrew HIPC
/// page. The second word has address bits 32 and up at bits 0 to 15, and
/// the size at bits 16 to 31.
fn receive_list_buffer(address_low: u32, word1: u32) -> Buffer {
    let word1 = u64::from(word1);
    Buffer {
        address: u64::from(address_low) | (word1 & 0xffff) << 32,
        size: word1 >> 16,
    }
}

/// The number of receive list (C) descriptors for the ReceiveListCount
/// field of Header1, from the Switchbrew HIPC page: 0 disables the list, 1
/// is a buffer in the message after the raw data, 2 is one descriptor, and
/// a larger value N is N - 2 descriptors.
fn receive_list_count(field: usize) -> usize {
    match field {
        0 | 1 => 0,
        2 => 1,
        n => n - 2,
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
/// the CMIF header, as the Switchbrew HIPC page describes. A reply from a
/// domain has `domain_objects`, the IDs of its output objects. Returns
/// `None` if the reply does not fit in a message.
pub fn reply_message(reply: &Reply, domain_objects: Option<&[u32]>) -> Option<[u8; MESSAGE_SIZE]> {
    let handles = reply.copy_handles.len() + reply.move_handles.len();
    let has_special = handles != 0;
    if reply.copy_handles.len() > 15 || reply.move_handles.len() > 15 {
        return None;
    }
    let raw_start = 8 + if has_special { 4 + 4 * handles } else { 0 };
    let domain_size = domain_objects.map_or(0, |ids| DOMAIN_HEADER_SIZE + 4 * ids.len());
    let raw_size = 0x10 + CMIF_HEADER_SIZE + reply.data.len() + domain_size;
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
    let mut cmif = offset.next_multiple_of(16);
    if let Some(ids) = domain_objects {
        // CmifDomainMessageOutHeader: the output object count.
        put(cmif, ids.len() as u32);
        let after_data = cmif + DOMAIN_HEADER_SIZE + CMIF_HEADER_SIZE + reply.data.len();
        for (i, &id) in ids.iter().enumerate() {
            put(after_data + 4 * i, id);
        }
        cmif += DOMAIN_HEADER_SIZE;
    }
    put(cmif, CMIF_OUT_MAGIC);
    put(cmif + 8, reply.result);
    let data = cmif + CMIF_HEADER_SIZE;
    message[data..data + reply.data.len()].copy_from_slice(&reply.data);
    Some(message)
}

/// The TIPC message for `reply` to a request of `message_type`: HeaderData
/// with the type of the request, the special header and the handles if
/// there are handles, and the raw data with the Result code and the output
/// values. Returns `None` if the reply does not fit in a message.
pub fn tipc_reply_message(reply: &Reply, message_type: u16) -> Option<[u8; MESSAGE_SIZE]> {
    let handles = reply.copy_handles.len() + reply.move_handles.len();
    let has_special = handles != 0;
    if reply.copy_handles.len() > 15 || reply.move_handles.len() > 15 {
        return None;
    }
    let raw_start = 8 + if has_special { 4 + 4 * handles } else { 0 };
    let raw_words = (4 + reply.data.len()).div_ceil(4);
    if raw_start + 4 * raw_words > MESSAGE_SIZE {
        return None;
    }
    let mut message = [0; MESSAGE_SIZE];
    let mut put = |offset: usize, value: u32| {
        message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(0, message_type.into());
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
    put(offset, reply.result);
    message[offset + 4..offset + 4 + reply.data.len()].copy_from_slice(&reply.data);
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
        let request = parse_request(
            &request(1, false, &[], &name),
            0x51,
            /* domain= */ false,
        )
        .unwrap();
        assert_eq!(request.message_type, 4);
        assert_eq!(request.command, 1);
        assert_eq!(request.pid, None);
        assert_eq!(request.bytes::<8>(0), Some(*b"set:sys\0"));
        assert_eq!(request.bytes::<8>(16), None);
    }

    #[test]
    fn parses_the_process_id_and_handles() {
        let request = parse_request(
            &request(0, true, &[0x1234, 0x5678], &[0; 8]),
            0x51,
            /* domain= */ false,
        )
        .unwrap();
        // The kernel gives the process ID, not the placeholder.
        assert_eq!(request.pid, Some(0x51));
        assert_eq!(request.copy_handles, [0x1234, 0x5678]);
        assert_eq!(request.command, 0);
    }

    #[test]
    fn parses_a_close_message() {
        let mut message = [0; MESSAGE_SIZE];
        message[0] = 2;
        let request = parse_request(&message, 0x51, /* domain= */ false).unwrap();
        assert_eq!(request.message_type, TYPE_CLOSE);
    }

    /// A TIPC request as libnx tipcMakeRequest makes it: the command ID
    /// plus 16 as the type, the process ID, one copy handle, and the
    /// input parameters as the raw data.
    #[test]
    fn parses_a_tipc_request() {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(0, 16 + 2);
        put(4, 3 | 1 << 31);
        put(8, 1 | 1 << 1);
        put(20, 0x1234);
        put(24, 0xa);
        put(28, 0xb);
        put(32, 0xc);
        let request = parse_request(&message, 0x51, /* domain= */ false).unwrap();
        assert!(request.is_tipc());
        assert_eq!(request.command, 2);
        assert_eq!(request.pid, Some(0x51));
        assert_eq!(request.copy_handles, [0x1234]);
        assert_eq!(request.data, [0xa, 0, 0, 0, 0xb, 0, 0, 0, 0xc, 0, 0, 0]);
    }

    #[test]
    fn parses_a_tipc_close_message() {
        let mut message = [0; MESSAGE_SIZE];
        message[0] = 15;
        let request = parse_request(&message, 0x51, /* domain= */ false).unwrap();
        assert_eq!(request.message_type, TYPE_TIPC_CLOSE);
        assert!(request.is_tipc());
    }

    #[test]
    fn a_tipc_message_to_a_domain_is_an_error() {
        let mut message = [0; MESSAGE_SIZE];
        message[0] = 16;
        assert_eq!(
            parse_request(&message, 0x51, /* domain= */ true),
            Err(MessageError::TipcToDomain)
        );
    }

    /// The reply has the type of the request, then the special header
    /// and the handles, then the Result code and the output values with
    /// no padding.
    #[test]
    fn a_tipc_reply_has_the_result_before_the_data() {
        let reply = Reply {
            result: 0x415,
            data: vec![1, 2, 3, 4, 5],
            copy_handles: vec![],
            move_handles: vec![0x77],
        };
        let message = tipc_reply_message(&reply, 16 + 1).unwrap();
        let word =
            |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
        assert_eq!(word(0), 17);
        assert_eq!(word(4), 3 | 1 << 31);
        assert_eq!([word(8), word(12), word(16)], [1 << 5, 0x77, 0x415]);
        assert_eq!(message[20..26], [1, 2, 3, 4, 5, 0]);
        let without_handles = tipc_reply_message(&Reply::with_result(0), 16).unwrap();
        assert_eq!(without_handles[..12], [16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// A request with one buffer of each kind, as libnx hipcMakeRequest
    /// lays them out: the X, A, B and W descriptors after HeaderData, then
    /// the raw data, then the C descriptor (receive list mode 2: one
    /// descriptor). The addresses use more than 32 bits.
    #[test]
    fn parses_the_buffer_descriptors() {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(0, 4 | 1 << 16 | 1 << 20 | 1 << 24 | 1 << 28);
        let raw_words = 8;
        put(4, raw_words | 2 << 10);
        // X: index 1, address 0x7a_5678_9abc (high 0x7, mid 0xa), size 0x40.
        put(8, 1 | 0x7 << 6 | 0xa << 12 | 0x40 << 16);
        put(12, 0x5678_9abc);
        // A: size 0x1_0000_0010, address 0x23_1111_2220 (high 0x2, mid 0x3),
        // mode 1.
        put(16, 0x10);
        put(20, 0x1111_2220);
        put(24, 1 | 0x2 << 2 | 0x1 << 24 | 0x3 << 28);
        // B: size 0x2000 at 0x80_0000_1000.
        put(28, 0x2000);
        put(32, 0x1000);
        put(36, 0x8 << 2);
        // W: size 0x30 at 0x4000.
        put(40, 0x30);
        put(44, 0x4000);
        put(48, 0);
        let raw: usize = 52;
        let cmif = raw.next_multiple_of(16);
        message[cmif..cmif + 4].copy_from_slice(b"SFCI");
        message[cmif + 8] = 5;
        // C after the raw data: size 0x80 at 0x12_3456_7000.
        let receive = raw + 4 * raw_words as usize;
        message[receive..receive + 4].copy_from_slice(&0x3456_7000_u32.to_le_bytes());
        message[receive + 4..receive + 8].copy_from_slice(&(0x12_u32 | 0x80 << 16).to_le_bytes());
        let request = parse_request(&message, 0x51, /* domain= */ false).unwrap();
        let buffer = |address, size| Buffer { address, size };
        assert_eq!(request.pointers, [buffer(0x7a_5678_9abc, 0x40)]);
        assert_eq!(request.sends, [buffer(0x23_1111_2220, 0x1_0000_0010)]);
        assert_eq!(request.receives, [buffer(0x80_0000_1000, 0x2000)]);
        assert_eq!(request.exchanges, [buffer(0x4000, 0x30)]);
        assert_eq!(request.receive_list, [buffer(0x12_3456_7000, 0x80)]);
        assert_eq!(request.command, 5);
    }

    #[test]
    fn descriptors_must_fit_in_the_message() {
        // 15 descriptors of each map kind: 540 bytes.
        let message = message_with(4 | 0xf << 20 | 0xf << 24 | 0xf << 28, 0, 0, 0);
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::TooLong)
        );
        // One receive list descriptor (mode 2) after raw data that ends at
        // 0x100.
        let mut message = request(1, false, &[], &[]);
        message[4..6].copy_from_slice(&(0x3e_u16 | 2 << 10).to_le_bytes());
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::TooLong)
        );
    }

    /// Writes HeaderData, a special header with `copies` copy handles
    /// (0x100 + i) and `moves` move handles (0x200 + i), and a CMIF header
    /// with command 9 after `descriptors` bytes of descriptors.
    fn message_with(
        header0: u32,
        copies: u32,
        moves: u32,
        descriptors: usize,
    ) -> [u8; MESSAGE_SIZE] {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        let has_special = copies + moves != 0;
        let mut offset = 8;
        if has_special {
            put(offset, copies << 1 | moves << 5);
            offset += 4;
            for i in 0..copies {
                put(offset, 0x100 + i);
                offset += 4;
            }
            for i in 0..moves {
                put(offset, 0x200 + i);
                offset += 4;
            }
        }
        offset += descriptors;
        let cmif = offset.next_multiple_of(16);
        let raw_words = ((cmif + 16 - offset) / 4) as u32;
        put(0, header0);
        put(4, raw_words | u32::from(has_special) << 31);
        put(cmif, u32::from_le_bytes(*b"SFCI"));
        put(cmif + 8, 9);
        message
    }

    #[test]
    fn parses_copy_handles_before_move_handles() {
        let request = parse_request(&message_with(4, 9, 2, 0), 0x51, /* domain= */ false).unwrap();
        let copies: Vec<u32> = (0x100..0x109).collect();
        assert_eq!(request.copy_handles, copies);
        assert_eq!(request.move_handles, [0x200, 0x201]);
        assert_eq!(request.command, 9);
    }

    #[test]
    fn a_pointer_descriptor_has_8_bytes_and_an_exchange_descriptor_12() {
        // One X descriptor: the raw data starts at 16.
        let request = parse_request(
            &message_with(4 | 1 << 16, 0, 0, 8),
            0x51,
            /* domain= */ false,
        )
        .unwrap();
        assert_eq!((request.pointers.len(), request.command), (1, 9));
        // One W descriptor: the raw data starts at 20, the CMIF header at 32.
        let request = parse_request(
            &message_with(4 | 1 << 28, 0, 0, 12),
            0x51,
            /* domain= */ false,
        )
        .unwrap();
        assert_eq!((request.exchanges.len(), request.command), (1, 9));
    }

    #[test]
    fn receive_list_count_follows_the_switchbrew_rule() {
        let counts: Vec<usize> = [0, 1, 2, 3, 15]
            .into_iter()
            .map(receive_list_count)
            .collect();
        assert_eq!(counts, [0, 0, 1, 1, 13]);
    }

    #[test]
    fn a_message_can_end_at_0x100() {
        let mut message = request(1, false, &[], &[]);
        // 0x3e raw words from offset 8: the message ends at 0x100.
        message[4..6].copy_from_slice(&0x3e_u16.to_le_bytes());
        assert!(parse_request(&message, 0, /* domain= */ false).is_ok());
        message[4..6].copy_from_slice(&0x3f_u16.to_le_bytes());
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::TooLong)
        );
    }

    #[test]
    fn reply_has_copy_handles_before_move_handles() {
        let reply = Reply {
            result: 0,
            data: vec![],
            copy_handles: vec![0x11, 0x12],
            move_handles: vec![0x21],
        };
        let message = reply_message(&reply, /* domain_objects= */ None).unwrap();
        let word =
            |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
        // Two copy handles (bits 1-4) and one move handle (bits 5-8).
        assert_eq!(word(8), 2 << 1 | 1 << 5);
        assert_eq!([word(12), word(16), word(20)], [0x11, 0x12, 0x21]);
        assert_eq!(&message[32..36], b"SFCO");
    }

    #[test]
    fn errors() {
        let mut message = request(1, false, &[], &[]);
        message[0] = 1;
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::UnsupportedType(1))
        );
        let mut message = request(1, false, &[], &[]);
        message[0x10] = b'X';
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::NoCmifHeader)
        );
        let mut message = request(1, false, &[], &[]);
        // 0x3ff raw words.
        message[4..6].copy_from_slice(&0x3ff_u16.to_le_bytes());
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::TooLong)
        );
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
        let message = reply_message(&reply, /* domain_objects= */ None).unwrap();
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
        let message =
            reply_message(&Reply::with_result(0xe401), /* domain_objects= */ None).unwrap();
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
        assert_eq!(reply_message(&reply, /* domain_objects= */ None), None);
    }

    /// A request to object `object` of a domain, as libnx cmifMakeRequest
    /// makes it: `kind`, the input objects `objects`, and for an invoke,
    /// the CMIF header with `command` and `data`.
    fn domain_request(
        message_type: u16,
        kind: u8,
        object: u32,
        objects: &[u32],
        command: u32,
        data: &[u8],
    ) -> [u8; MESSAGE_SIZE] {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        let payload = 16 + data.len();
        let size = 16 + 16 + 4 * objects.len() + payload;
        put(0, u32::from(message_type));
        put(4, size.div_ceil(4) as u32);
        // The raw data starts at 8. The domain header is at 16.
        put(
            16,
            u32::from(kind) | (objects.len() as u32) << 8 | (payload as u32) << 16,
        );
        put(20, object);
        for (i, &id) in objects.iter().enumerate() {
            put(32 + payload + 4 * i, id);
        }
        if kind == DOMAIN_INVOKE {
            put(32, u32::from_le_bytes(*b"SFCI"));
            put(40, command);
            message[48..48 + data.len()].copy_from_slice(data);
        }
        message
    }

    #[test]
    fn parses_a_request_to_a_domain() {
        let data: Vec<u8> = (1..=16).collect();
        let message = domain_request(4, DOMAIN_INVOKE, 3, &[7, 8], 2, &data);
        let request = parse_request(&message, 0x51, /* domain= */ true).unwrap();
        assert_eq!(
            request.domain,
            Some(DomainRequest {
                kind: DOMAIN_INVOKE,
                object: 3,
                objects: vec![7, 8],
            })
        );
        assert_eq!(request.command, 2);
        assert_eq!(request.data, data);
    }

    #[test]
    fn parses_a_release_of_a_domain_object() {
        let message = domain_request(4, DOMAIN_RELEASE, 5, &[], 0, &[]);
        let request = parse_request(&message, 0x51, /* domain= */ true).unwrap();
        let domain = request.domain.unwrap();
        assert_eq!((domain.kind, domain.object), (DOMAIN_RELEASE, 5));
    }

    /// A control message has no domain header, also to a domain.
    #[test]
    fn a_control_message_to_a_domain_has_no_domain_header() {
        let mut message = request(3, /* send_pid= */ false, &[], &[]);
        message[0] = TYPE_CONTROL as u8;
        let request = parse_request(&message, 0x51, /* domain= */ true).unwrap();
        assert_eq!((request.domain, request.command), (None, 3));
    }

    #[test]
    fn domain_request_errors() {
        let message = domain_request(4, 3, 5, &[], 0, &[]);
        assert_eq!(
            parse_request(&message, 0, /* domain= */ true),
            Err(MessageError::UnsupportedDomainRequest(3))
        );
        // A domain header that gives 0x100 bytes of CMIF message.
        let mut message = domain_request(4, DOMAIN_INVOKE, 5, &[], 0, &[]);
        message[18..20].copy_from_slice(&0x100_u16.to_le_bytes());
        assert_eq!(
            parse_request(&message, 0, /* domain= */ true),
            Err(MessageError::DomainTooLong)
        );
        // The same message to a session that is not a domain.
        let message = domain_request(4, DOMAIN_INVOKE, 5, &[], 0, &[]);
        assert_eq!(
            parse_request(&message, 0, /* domain= */ false),
            Err(MessageError::NoCmifHeader)
        );
    }

    /// Reads a reply from a domain the way libnx cmifParseResponse does
    /// with is_domain: the output object count, the CMIF header after the
    /// domain header, and the object IDs after the output values.
    #[test]
    fn a_reply_from_a_domain_has_the_object_ids_after_the_data() {
        let reply = Reply {
            data: vec![1, 2, 3, 4],
            ..Reply::default()
        };
        let message = reply_message(&reply, Some(&[6, 9])).unwrap();
        let word =
            |offset: usize| u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
        // 0x10 bytes of padding, the domain and CMIF headers, the data and
        // two IDs: 0x3c bytes in 15 words.
        assert_eq!(word(4), 15);
        assert_eq!(word(16), 2);
        assert_eq!(&message[32..36], b"SFCO");
        assert_eq!(message[48..52], [1, 2, 3, 4]);
        assert_eq!([word(52), word(56)], [6, 9]);
    }
}

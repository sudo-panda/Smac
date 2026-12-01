// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Decompression of LZ4 blocks, the compression of NSO segments.
//!
//! The format is the LZ4 Block Format (doc/lz4_Block_format.md in
//! https://github.com/lz4/lz4): a block is a list of sequences. A sequence
//! is a token, the literal length, the literals, a 16-bit offset and the
//! match length. The last sequence has only literals.

use std::fmt;

/// Why a block does not decompress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lz4Error {
    /// The block ends inside a sequence.
    Truncated,
    /// A match has offset 0, which the format makes invalid.
    ZeroOffset { position: usize },
    /// A match starts before the start of the output.
    OffsetTooFar { offset: usize, position: usize },
    /// The output is longer than the expected size.
    TooLong { size: usize },
    /// The output has a different size than the expected size.
    WrongSize { size: usize, actual: usize },
}

impl fmt::Display for Lz4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lz4Error::Truncated => write!(f, "the LZ4 block ends inside a sequence"),
            Lz4Error::ZeroOffset { position } => {
                write!(f, "an LZ4 match at output byte {position:#x} has offset 0")
            }
            Lz4Error::OffsetTooFar { offset, position } => write!(
                f,
                "an LZ4 match at output byte {position:#x} has offset {offset:#x}, before the \
                 start of the output"
            ),
            Lz4Error::TooLong { size } => {
                write!(f, "the LZ4 block decompresses to more than {size:#x} bytes")
            }
            Lz4Error::WrongSize { size, actual } => write!(
                f,
                "the LZ4 block decompresses to {actual:#x} bytes, not {size:#x}"
            ),
        }
    }
}

impl std::error::Error for Lz4Error {}

/// The match length that the low field of the token adds to.
const MIN_MATCH: usize = 4;

/// Decompresses `block`, which must decompress to `size` bytes.
pub fn decompress(block: &[u8], size: usize) -> Result<Vec<u8>, Lz4Error> {
    let mut output = Vec::with_capacity(size);
    let mut at = 0;
    loop {
        let token = *block.get(at).ok_or(Lz4Error::Truncated)?;
        at += 1;
        let literals = length(block, &mut at, token >> 4)?;
        let end = at
            .checked_add(literals)
            .filter(|&end| end <= block.len())
            .ok_or(Lz4Error::Truncated)?;
        if output.len() + literals > size {
            return Err(Lz4Error::TooLong { size });
        }
        output.extend_from_slice(&block[at..end]);
        at = end;
        // The last sequence ends the block after its literals.
        if at == block.len() {
            break;
        }
        let offset = block
            .get(at..at + 2)
            .map(|bytes| usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
            .ok_or(Lz4Error::Truncated)?;
        at += 2;
        let position = output.len();
        if offset == 0 {
            return Err(Lz4Error::ZeroOffset { position });
        }
        if offset > position {
            return Err(Lz4Error::OffsetTooFar { offset, position });
        }
        let match_length = length(block, &mut at, token & 0xf)? + MIN_MATCH;
        if position + match_length > size {
            return Err(Lz4Error::TooLong { size });
        }
        // The bytes are copied one at a time, so a match can repeat the
        // bytes that it copies.
        for i in position - offset..position - offset + match_length {
            output.push(output[i]);
        }
    }
    if output.len() != size {
        return Err(Lz4Error::WrongSize {
            size,
            actual: output.len(),
        });
    }
    Ok(output)
}

/// A literal or match length: the 4-bit `field` of the token, and if it is
/// 15, the bytes after it at `at` up to and including the first byte that
/// is not 255.
fn length(block: &[u8], at: &mut usize, field: u8) -> Result<usize, Lz4Error> {
    let mut length = usize::from(field);
    if field == 15 {
        loop {
            let byte = *block.get(*at).ok_or(Lz4Error::Truncated)?;
            *at += 1;
            length += usize::from(byte);
            if byte != 255 {
                break;
            }
        }
    }
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_of_literals_decompresses_to_them() {
        // Token 0x50: five literals and no match.
        assert_eq!(decompress(b"\x50hello", 5).unwrap(), b"hello");
        // The empty input is one zero token.
        assert_eq!(decompress(b"\x00", 0).unwrap(), b"");
    }

    #[test]
    fn a_match_copies_earlier_output() {
        // "abc", then a match of 6 bytes at offset 3 (token low field 2),
        // then the literals "end".
        let block = b"\x32abc\x03\x00\x30end";
        assert_eq!(decompress(block, 12).unwrap(), b"abcabcabcend");
    }

    #[test]
    fn a_match_longer_than_its_offset_repeats_its_bytes() {
        // "a", then a match of 19 + 1 bytes at offset 1: the low field 15
        // and one more byte of 1.
        let block = b"\x1fa\x01\x00\x01\x00";
        assert_eq!(decompress(block, 21).unwrap(), [b'a'; 21]);
    }

    #[test]
    fn length_bytes_add_up_to_the_end_of_a_length() {
        // Example 2 of the format: 280 literals are 15, 255 and 10.
        let mut block = vec![0xf0, 255, 10];
        block.extend((0..280).map(|i| i as u8));
        let expected: Vec<u8> = (0..280).map(|i| i as u8).collect();
        assert_eq!(decompress(&block, 280).unwrap(), expected);
        // Example 3: 15 literals are 15 and 0.
        let mut block = vec![0xf0, 0];
        block.extend([7; 15]);
        assert_eq!(decompress(&block, 15).unwrap(), [7; 15]);
    }

    #[test]
    fn a_block_that_ends_inside_a_sequence_is_truncated() {
        // Fewer literals than the token gives.
        assert_eq!(decompress(b"\x50hell", 5), Err(Lz4Error::Truncated));
        // No byte after a length field of 15.
        assert_eq!(decompress(b"\xf0", 15), Err(Lz4Error::Truncated));
        // One byte of the offset.
        assert_eq!(decompress(b"\x10a\x01", 5), Err(Lz4Error::Truncated));
        // No token.
        assert_eq!(decompress(b"", 0), Err(Lz4Error::Truncated));
    }

    #[test]
    fn a_match_must_have_an_offset_in_the_output() {
        assert_eq!(
            decompress(b"\x10a\x00\x00\x00", 5),
            Err(Lz4Error::ZeroOffset { position: 1 })
        );
        assert_eq!(
            decompress(b"\x10a\x02\x00\x00", 5),
            Err(Lz4Error::OffsetTooFar {
                offset: 2,
                position: 1
            })
        );
    }

    #[test]
    fn the_output_must_have_the_expected_size() {
        assert_eq!(
            decompress(b"\x50hello", 4),
            Err(Lz4Error::TooLong { size: 4 })
        );
        // A match of 4 bytes after one literal is 5 bytes.
        assert_eq!(
            decompress(b"\x10a\x01\x00\x00", 4),
            Err(Lz4Error::TooLong { size: 4 })
        );
        assert_eq!(
            decompress(b"\x50hello", 6),
            Err(Lz4Error::WrongSize { size: 6, actual: 5 })
        );
    }

    #[test]
    fn errors_say_what_is_wrong() {
        assert_eq!(
            Lz4Error::OffsetTooFar {
                offset: 2,
                position: 1
            }
            .to_string(),
            "an LZ4 match at output byte 0x1 has offset 0x2, before the start of the output"
        );
        assert_eq!(
            Lz4Error::WrongSize { size: 6, actual: 5 }.to_string(),
            "the LZ4 block decompresses to 0x5 bytes, not 0x6"
        );
    }
}

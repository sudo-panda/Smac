// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The NRO executable format: the format of homebrew programs.
//!
//! The header layout comes from the Switchbrew NRO0 page
//! (https://switchbrew.org/wiki/NRO0). An NRO is loaded as one image: the
//! bytes at memory offset N come from file offset N. The text, read-only
//! and data segments are next to each other in that order (Switchbrew
//! Memory_layout page), and the BSS comes after the data segment.

use std::fmt;

use crate::mmu::GRANULE;

/// The size of the NRO header, from the start of the file.
pub const HEADER_SIZE: u64 = 0x80;

const MAGIC: [u8; 4] = *b"NRO0";

/// Flags bit 1: [23.0.0+] the segments are compressed.
const FLAG_COMPRESSED: u32 = 1 << 1;

/// A segment of the image: `size` bytes at `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub offset: u64,
    pub size: u64,
}

impl Segment {
    pub fn end(self) -> u64 {
        self.offset + self.size
    }
}

/// A parsed NRO.
#[derive(Clone, Copy, Debug)]
pub struct Nro<'a> {
    image: &'a [u8],
    pub text: Segment,
    pub ro: Segment,
    pub data: Segment,
    /// The size of the zeroed memory after the data segment. It need not
    /// be a multiple of 4 KiB.
    pub bss_size: u64,
}

/// Why an NRO cannot be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NroError {
    TooShort {
        len: usize,
    },
    BadMagic {
        magic: [u8; 4],
    },
    Compressed,
    /// The header size field is larger than the file, or smaller than the
    /// header.
    BadSize {
        size: u64,
        len: usize,
    },
    Unaligned {
        segment: &'static str,
        offset: u64,
        size: u64,
    },
    /// A segment is not where the layout puts it: text at 0, and each
    /// other segment at the end of the one before.
    OutOfPlace {
        segment: &'static str,
        offset: u64,
        expected: u64,
    },
    /// The data segment does not end at the end of the image.
    DataEnd {
        data_end: u64,
        size: u64,
    },
    /// The text segment is smaller than the header that it holds.
    TextTooSmall {
        size: u64,
    },
}

impl fmt::Display for NroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NroError::TooShort { len } => {
                write!(f, "NRO file is {len:#x} bytes, smaller than its header")
            }
            NroError::BadMagic { magic } => {
                write!(f, "not an NRO: the magic is {magic:02x?}, not \"NRO0\"")
            }
            NroError::Compressed => write!(f, "unsupported NRO: the segments are compressed"),
            NroError::BadSize { size, len } => write!(
                f,
                "NRO size {size:#x} does not fit the file ({len:#x} bytes) and the header"
            ),
            NroError::Unaligned {
                segment,
                offset,
                size,
            } => write!(
                f,
                "NRO {segment} segment at {offset:#x}, size {size:#x}, is not 4 KiB aligned"
            ),
            NroError::OutOfPlace {
                segment,
                offset,
                expected,
            } => write!(
                f,
                "NRO {segment} segment is at {offset:#x}, not at {expected:#x}"
            ),
            NroError::DataEnd { data_end, size } => write!(
                f,
                "NRO data segment ends at {data_end:#x}, not at the image end {size:#x}"
            ),
            NroError::TextTooSmall { size } => {
                write!(
                    f,
                    "NRO text segment ({size:#x} bytes) is smaller than the header"
                )
            }
        }
    }
}

impl std::error::Error for NroError {}

impl<'a> Nro<'a> {
    /// Parses the header of the NRO file `bytes`. Bytes after the image
    /// (for example the homebrew asset section) are not part of the image.
    pub fn parse(bytes: &'a [u8]) -> Result<Nro<'a>, NroError> {
        if (bytes.len() as u64) < HEADER_SIZE {
            return Err(NroError::TooShort { len: bytes.len() });
        }
        let word = |offset: usize| {
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as u64
        };
        let magic: [u8; 4] = bytes[0x10..0x14].try_into().unwrap();
        if magic != MAGIC {
            return Err(NroError::BadMagic { magic });
        }
        if word(0x1c) as u32 & FLAG_COMPRESSED != 0 {
            return Err(NroError::Compressed);
        }
        let size = word(0x18);
        if size < HEADER_SIZE || size > bytes.len() as u64 {
            return Err(NroError::BadSize {
                size,
                len: bytes.len(),
            });
        }
        let segment = |offset: usize| Segment {
            offset: word(offset),
            size: word(offset + 4),
        };
        let segments = [
            ("text", segment(0x20)),
            ("read-only", segment(0x28)),
            ("data", segment(0x30)),
        ];
        let mut expected = 0;
        for (name, segment) in segments {
            if !segment.offset.is_multiple_of(GRANULE) || !segment.size.is_multiple_of(GRANULE) {
                return Err(NroError::Unaligned {
                    segment: name,
                    offset: segment.offset,
                    size: segment.size,
                });
            }
            if segment.offset != expected {
                return Err(NroError::OutOfPlace {
                    segment: name,
                    offset: segment.offset,
                    expected,
                });
            }
            expected = segment.end();
        }
        let [(_, text), (_, ro), (_, data)] = segments;
        if data.end() != size {
            return Err(NroError::DataEnd {
                data_end: data.end(),
                size,
            });
        }
        if text.size < HEADER_SIZE {
            return Err(NroError::TextTooSmall { size: text.size });
        }
        Ok(Nro {
            image: &bytes[..size as usize],
            text,
            ro,
            data,
            bss_size: word(0x38),
        })
    }

    /// The bytes of `segment`.
    pub fn bytes(&self, segment: Segment) -> &'a [u8] {
        &self.image[segment.offset as usize..segment.end() as usize]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An NRO header for segments of `text`, `ro` and `data` bytes, with
    /// the image size at the data end. Byte `i` of the image after the
    /// header is `i % 251`.
    pub(crate) fn nro(text: u64, ro: u64, data: u64, bss: u64) -> Vec<u8> {
        let size = text + ro + data;
        let mut bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut put = |offset: usize, value: u64| {
            bytes[offset..offset + 4].copy_from_slice(&(value as u32).to_le_bytes());
        };
        put(0x14, 0);
        put(0x18, size);
        put(0x1c, 0);
        put(0x20, 0);
        put(0x24, text);
        put(0x28, text);
        put(0x2c, ro);
        put(0x30, text + ro);
        put(0x34, data);
        put(0x38, bss);
        bytes[0x10..0x14].copy_from_slice(b"NRO0");
        bytes
    }

    fn set(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn parses_the_segments() {
        let bytes = nro(0x2000, 0x1000, 0x3000, 0x1800);
        let nro = Nro::parse(&bytes).unwrap();
        assert_eq!(
            nro.text,
            Segment {
                offset: 0,
                size: 0x2000
            }
        );
        assert_eq!(
            nro.ro,
            Segment {
                offset: 0x2000,
                size: 0x1000
            }
        );
        assert_eq!(
            nro.data,
            Segment {
                offset: 0x3000,
                size: 0x3000
            }
        );
        assert_eq!(nro.bss_size, 0x1800);
        assert_eq!(nro.bytes(nro.ro), &bytes[0x2000..0x3000]);
        assert_eq!(nro.bytes(nro.data), &bytes[0x3000..0x6000]);
    }

    #[test]
    fn bytes_after_the_image_are_not_part_of_it() {
        let mut bytes = nro(0x1000, 0x1000, 0x1000, 0);
        bytes.extend_from_slice(b"ASET");
        let nro = Nro::parse(&bytes).unwrap();
        assert_eq!(nro.bytes(nro.data), &bytes[0x2000..0x3000]);
    }

    #[test]
    fn a_file_smaller_than_the_header_is_an_error() {
        let bytes = nro(0x1000, 0, 0, 0);
        let error = Nro::parse(&bytes[..0x7f]).unwrap_err();
        assert_eq!(error, NroError::TooShort { len: 0x7f });
    }

    #[test]
    fn another_magic_is_an_error() {
        let mut bytes = nro(0x1000, 0, 0, 0);
        bytes[0x10..0x14].copy_from_slice(b"NSO0");
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(error, NroError::BadMagic { magic: *b"NSO0" });
        assert_eq!(
            error.to_string(),
            "not an NRO: the magic is [4e, 53, 4f, 30], not \"NRO0\""
        );
    }

    #[test]
    fn compressed_segments_are_unsupported() {
        let mut bytes = nro(0x1000, 0, 0, 0);
        // Flags bit 1 (Switchbrew NRO0 page).
        set(&mut bytes, 0x1c, 1 << 1);
        assert_eq!(Nro::parse(&bytes).unwrap_err(), NroError::Compressed);
    }

    #[test]
    fn a_size_larger_than_the_file_is_an_error() {
        let bytes = nro(0x1000, 0x1000, 0x1000, 0);
        let error = Nro::parse(&bytes[..0x2fff]).unwrap_err();
        assert_eq!(
            error,
            NroError::BadSize {
                size: 0x3000,
                len: 0x2fff
            }
        );
    }

    #[test]
    fn a_size_smaller_than_the_header_is_an_error() {
        let mut bytes = nro(0x1000, 0, 0, 0);
        set(&mut bytes, 0x18, 0x7f);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(
            error,
            NroError::BadSize {
                size: 0x7f,
                len: 0x1000
            }
        );
    }

    #[test]
    fn an_unaligned_segment_is_an_error() {
        let mut bytes = nro(0x1000, 0x1000, 0x1000, 0);
        set(&mut bytes, 0x2c, 0x800);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(
            error,
            NroError::Unaligned {
                segment: "read-only",
                offset: 0x1000,
                size: 0x800
            }
        );
    }

    #[test]
    fn a_gap_between_segments_is_an_error() {
        let mut bytes = nro(0x1000, 0x1000, 0x1000, 0);
        set(&mut bytes, 0x30, 0x3000);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(
            error,
            NroError::OutOfPlace {
                segment: "data",
                offset: 0x3000,
                expected: 0x2000
            }
        );
    }

    #[test]
    fn text_that_does_not_start_at_zero_is_an_error() {
        let mut bytes = nro(0x2000, 0, 0, 0);
        set(&mut bytes, 0x20, 0x1000);
        set(&mut bytes, 0x24, 0x1000);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(
            error,
            NroError::OutOfPlace {
                segment: "text",
                offset: 0x1000,
                expected: 0
            }
        );
    }

    #[test]
    fn data_that_does_not_end_at_the_image_end_is_an_error() {
        let mut bytes = nro(0x1000, 0x1000, 0x1000, 0);
        set(&mut bytes, 0x34, 0);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(
            error,
            NroError::DataEnd {
                data_end: 0x2000,
                size: 0x3000
            }
        );
    }

    #[test]
    fn text_smaller_than_the_header_is_an_error() {
        let mut bytes = nro(0x1000, 0, 0, 0);
        set(&mut bytes, 0x24, 0);
        set(&mut bytes, 0x28, 0);
        set(&mut bytes, 0x2c, 0x1000);
        set(&mut bytes, 0x30, 0x1000);
        set(&mut bytes, 0x34, 0);
        let error = Nro::parse(&bytes).unwrap_err();
        assert_eq!(error, NroError::TextTooSmall { size: 0 });
    }
}

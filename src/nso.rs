// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The NSO executable format: the format of the modules in an ExeFS.
//!
//! The header layout and the flags come from the Switchbrew NSO page
//! (https://switchbrew.org/wiki/NSO). The text, read-only and data
//! segments each have a place in the file and a place in memory, and each
//! one can be compressed: with LZ4 (`crate::lz4`), or [22.0.0+] with ZBIC
//! when flags bit 7 is set (`crate::zstd`). The BSS comes after the data
//! segment in memory.
//!
//! Smac does not check the SHA-256 hashes of the segments, even when the
//! flags ask for it: the standard library has no SHA-256, and a dump that
//! the user made is what the console loaded. A segment that does not
//! decompress to its size is an error.
//!
//! [20.0.0+] Flag bit 6 (ExecuteOnlyMemory) makes the text segment
//! execute-only on the console. Smac does not read the flag, and the
//! loader maps the text segment with read and execute access: a program
//! that runs on the console does not read its text.

use std::fmt;

use crate::lz4::{self, Lz4Error};
use crate::mmu::GRANULE;
use crate::zstd::{self, ZstdError};

/// The size of the NSO header, from the start of the file.
pub const HEADER_SIZE: usize = 0x100;

const MAGIC: [u8; 4] = *b"NSO0";

/// Flags bit 7: [22.0.0+] UseZbicCompression, compression based on zstd
/// instead of LZ4.
const FLAG_ZBIC: u32 = 1 << 7;

/// A segment of the module in memory: `bytes` at `offset` from the start
/// of the module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl Segment {
    pub fn end(&self) -> u64 {
        self.offset + self.bytes.len() as u64
    }
}

/// A parsed NSO, with its segments decompressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nso {
    pub text: Segment,
    pub ro: Segment,
    pub data: Segment,
    /// The size of the zeroed memory after the data segment.
    pub bss_size: u64,
    /// The dynamic string table and the dynamic symbol table (.dynstr and
    /// .dynsym), in the read-only segment: the extents at 0x90 and 0x98 of
    /// the header (Switchbrew NSO page). The loader does not check them:
    /// only the reports of `crate::symbols` read them.
    pub dynamic_strings: Extent,
    pub dynamic_symbols: Extent,
}

/// A range of a segment: an offset from its start and a size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    pub offset: u32,
    pub size: u32,
}

/// The names of the segments, in the order of the header.
const SEGMENTS: [&str; 3] = ["text", "ro", "data"];

/// Why an NSO cannot be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NsoError {
    TooShort {
        len: usize,
    },
    BadMagic {
        magic: [u8; 4],
    },
    /// The bytes of a segment are not all in the file.
    OutOfFile {
        segment: &'static str,
        offset: u64,
        size: u64,
        len: usize,
    },
    /// An uncompressed segment has a file size that is not its size.
    SizeMismatch {
        segment: &'static str,
        file_size: u64,
        size: u64,
    },
    Decompress {
        segment: &'static str,
        error: SegmentError,
    },
    /// The memory offset of a segment is not a multiple of 4 KiB.
    Unaligned {
        segment: &'static str,
        offset: u64,
    },
    /// A segment is not where the loader can map it: the text segment at
    /// 0, and each other segment at or after the 4 KiB-aligned end of the
    /// segment before it.
    OutOfPlace {
        segment: &'static str,
        offset: u64,
        minimum: u64,
    },
}

impl fmt::Display for NsoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NsoError::TooShort { len } => write!(
                f,
                "the NSO is {len:#x} bytes, shorter than its {HEADER_SIZE:#x}-byte header"
            ),
            NsoError::BadMagic { magic } => {
                write!(f, "the NSO starts with {magic:02x?}, not \"NSO0\"")
            }
            NsoError::OutOfFile {
                segment,
                offset,
                size,
                len,
            } => write!(
                f,
                "the NSO {segment} segment ({size:#x} bytes at file offset {offset:#x}) is not \
                 in the {len:#x}-byte file"
            ),
            NsoError::SizeMismatch {
                segment,
                file_size,
                size,
            } => write!(
                f,
                "the uncompressed NSO {segment} segment has {file_size:#x} bytes in the file \
                 and {size:#x} bytes in memory"
            ),
            NsoError::Decompress { segment, error } => {
                write!(f, "the NSO {segment} segment: {error}")
            }
            NsoError::Unaligned { segment, offset } => write!(
                f,
                "the NSO {segment} segment is at memory offset {offset:#x}, which is not a \
                 multiple of 4 KiB"
            ),
            NsoError::OutOfPlace {
                segment,
                offset,
                minimum,
            } => write!(
                f,
                "the NSO {segment} segment is at memory offset {offset:#x}, not at or after \
                 {minimum:#x}"
            ),
        }
    }
}

impl std::error::Error for NsoError {}

/// Why a compressed segment does not decompress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentError {
    Lz4(Lz4Error),
    Zbic(ZstdError),
}

impl fmt::Display for SegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SegmentError::Lz4(error) => write!(f, "{error}"),
            SegmentError::Zbic(error) => write!(f, "ZBIC: {error}"),
        }
    }
}

impl Nso {
    pub fn parse(bytes: &[u8]) -> Result<Nso, NsoError> {
        if bytes.len() < HEADER_SIZE {
            return Err(NsoError::TooShort { len: bytes.len() });
        }
        let word =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let magic: [u8; 4] = bytes[..4].try_into().unwrap();
        if magic != MAGIC {
            return Err(NsoError::BadMagic { magic });
        }
        let flags = word(0xc);
        let zbic = flags & FLAG_ZBIC != 0;
        let mut segments = Vec::new();
        let mut minimum = 0;
        for (i, name) in SEGMENTS.into_iter().enumerate() {
            // The segment headers are at 0x10, 0x20 and 0x30: file offset,
            // memory offset and size. The file sizes are at 0x60, 0x64
            // and 0x68.
            let header = 0x10 + 0x10 * i;
            let file_offset = u64::from(word(header));
            let offset = u64::from(word(header + 4));
            let size = u64::from(word(header + 8));
            let file_size = u64::from(word(0x60 + 4 * i));
            let compressed = flags & (1 << i) != 0;
            let file_bytes = usize::try_from(file_offset + file_size)
                .ok()
                .and_then(|end| bytes.get(file_offset as usize..end))
                .ok_or(NsoError::OutOfFile {
                    segment: name,
                    offset: file_offset,
                    size: file_size,
                    len: bytes.len(),
                })?;
            let segment_bytes = if compressed {
                let size = size as usize;
                let decompressed = if zbic {
                    zstd::decompress(zstd::Format::Zbic, file_bytes, size)
                        .map_err(SegmentError::Zbic)
                } else {
                    lz4::decompress(file_bytes, size).map_err(SegmentError::Lz4)
                };
                decompressed.map_err(|error| NsoError::Decompress {
                    segment: name,
                    error,
                })?
            } else if file_size == size {
                file_bytes.to_vec()
            } else {
                return Err(NsoError::SizeMismatch {
                    segment: name,
                    file_size,
                    size,
                });
            };
            if !offset.is_multiple_of(GRANULE) {
                return Err(NsoError::Unaligned {
                    segment: name,
                    offset,
                });
            }
            // The text segment is at 0.
            if offset < minimum || (i == 0 && offset != 0) {
                return Err(NsoError::OutOfPlace {
                    segment: name,
                    offset,
                    minimum,
                });
            }
            minimum = (offset + size).next_multiple_of(GRANULE);
            segments.push(Segment {
                offset,
                bytes: segment_bytes,
            });
        }
        let [text, ro, data] = segments.try_into().unwrap();
        let extent = |at: usize| Extent {
            offset: word(at),
            size: word(at + 4),
        };
        Ok(Nso {
            text,
            ro,
            data,
            bss_size: u64::from(word(0x3c)),
            dynamic_strings: extent(0x90),
            dynamic_symbols: extent(0x98),
        })
    }

    /// The size of the module in memory: up to the end of the BSS, a
    /// multiple of 4 KiB.
    pub fn size(&self) -> u64 {
        (self.data.end() + self.bss_size).next_multiple_of(GRANULE)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An LZ4 block of the literals `bytes`, with no match.
    fn literals_block(bytes: &[u8]) -> Vec<u8> {
        let mut block = Vec::new();
        if bytes.len() < 15 {
            block.push((bytes.len() as u8) << 4);
        } else {
            block.push(0xf0);
            let mut rest = bytes.len() - 15;
            while rest >= 255 {
                block.push(255);
                rest -= 255;
            }
            block.push(rest as u8);
        }
        block.extend_from_slice(bytes);
        block
    }

    /// The segments of a test NSO: memory offset and bytes.
    pub struct Layout {
        pub text: (u32, Vec<u8>),
        pub ro: (u32, Vec<u8>),
        pub data: (u32, Vec<u8>),
        pub bss_size: u32,
        /// The segments to compress, as in the flags: bit 0 for the text.
        pub compressed: u32,
    }

    impl Default for Layout {
        /// One page of 'T' text at 0, one page of 'R' at 0x1000, 0x800
        /// bytes of 'D' data at 0x2000 and 0x1000 bytes of BSS.
        fn default() -> Layout {
            Layout {
                text: (0, vec![b'T'; 0x1000]),
                ro: (0x1000, vec![b'R'; 0x1000]),
                data: (0x2000, vec![b'D'; 0x800]),
                bss_size: 0x1000,
                compressed: 0,
            }
        }
    }

    impl Layout {
        /// The NSO file: the header, then the segments in the file in
        /// their order.
        pub fn bytes(&self) -> Vec<u8> {
            let mut file = vec![0; HEADER_SIZE];
            file[..4].copy_from_slice(b"NSO0");
            let put = |file: &mut Vec<u8>, offset: usize, value: u32| {
                file[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
            };
            put(&mut file, 0xc, self.compressed);
            put(&mut file, 0x3c, self.bss_size);
            for (i, (offset, bytes)) in [&self.text, &self.ro, &self.data].into_iter().enumerate() {
                let stored = if self.compressed & (1 << i) == 0 {
                    bytes.clone()
                } else if self.compressed & FLAG_ZBIC != 0 {
                    zstd::tests::compress(zstd::Format::Zbic, bytes)
                } else {
                    literals_block(bytes)
                };
                let file_offset = file.len() as u32;
                put(&mut file, 0x10 + 0x10 * i, file_offset);
                put(&mut file, 0x14 + 0x10 * i, *offset);
                put(&mut file, 0x18 + 0x10 * i, bytes.len() as u32);
                put(&mut file, 0x60 + 4 * i, stored.len() as u32);
                file.extend_from_slice(&stored);
            }
            file
        }
    }

    #[test]
    fn segments_are_at_their_memory_offsets() {
        let nso = Nso::parse(&Layout::default().bytes()).unwrap();
        assert_eq!(nso.text.offset, 0);
        assert_eq!(nso.text.bytes, [b'T'; 0x1000]);
        assert_eq!(nso.ro.offset, 0x1000);
        assert_eq!(nso.ro.bytes, [b'R'; 0x1000]);
        assert_eq!(nso.data.offset, 0x2000);
        assert_eq!(nso.data.bytes, [b'D'; 0x800]);
        assert_eq!(nso.bss_size, 0x1000);
        // 0x800 bytes of data and 0x1000 of BSS end at 0x3800.
        assert_eq!(nso.size(), 0x4000);
    }

    #[test]
    fn the_header_gives_the_dynamic_tables() {
        let mut bytes = Layout::default().bytes();
        for (at, value) in [(0x90, 0x10_u32), (0x94, 0x20), (0x98, 0x30), (0x9c, 0x48)] {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let nso = Nso::parse(&bytes).unwrap();
        assert_eq!(
            nso.dynamic_strings,
            Extent {
                offset: 0x10,
                size: 0x20
            }
        );
        assert_eq!(
            nso.dynamic_symbols,
            Extent {
                offset: 0x30,
                size: 0x48
            }
        );
    }

    #[test]
    fn compressed_segments_are_decompressed() {
        let layout = Layout {
            compressed: 0b111,
            ..Layout::default()
        };
        let bytes = layout.bytes();
        // The literals blocks are a few bytes longer than the segments.
        assert!(bytes.len() > HEADER_SIZE + 0x2800);
        let nso = Nso::parse(&bytes).unwrap();
        assert_eq!(nso, Nso::parse(&Layout::default().bytes()).unwrap());
    }

    #[test]
    fn a_header_must_be_an_nso_header() {
        assert_eq!(
            Nso::parse(&[0; 0xff]),
            Err(NsoError::TooShort { len: 0xff })
        );
        let mut bytes = Layout::default().bytes();
        bytes[..4].copy_from_slice(b"NRO0");
        assert_eq!(
            Nso::parse(&bytes),
            Err(NsoError::BadMagic { magic: *b"NRO0" })
        );
    }

    /// Flags bit 7: the compressed segments are ZBIC frames.
    #[test]
    fn zbic_segments_are_decompressed() {
        let layout = Layout {
            compressed: FLAG_ZBIC | 0b111,
            ..Layout::default()
        };
        let bytes = layout.bytes();
        assert_eq!(bytes[0x100..0x104], *b"ZBIC");
        assert_eq!(
            Nso::parse(&bytes).unwrap(),
            Nso::parse(&Layout::default().bytes()).unwrap()
        );
        // The same frames with bit 7 clear are not LZ4 blocks of the size.
        let mut lz4 = bytes.clone();
        lz4[0xc] = 0b111;
        assert!(matches!(
            Nso::parse(&lz4),
            Err(NsoError::Decompress {
                error: SegmentError::Lz4(_),
                ..
            })
        ));
        // A ZBIC frame cut short.
        let layout = Layout {
            compressed: FLAG_ZBIC | 0b001,
            ..Layout::default()
        };
        let mut bytes = layout.bytes();
        bytes[0x60] -= 1;
        let error = Nso::parse(&bytes).unwrap_err();
        assert!(matches!(
            error,
            NsoError::Decompress {
                segment: "text",
                error: SegmentError::Zbic(_)
            }
        ));
        assert!(
            error
                .to_string()
                .starts_with("the NSO text segment: ZBIC: zstd: "),
            "{error}"
        );
    }

    #[test]
    fn segment_bytes_must_be_in_the_file() {
        let bytes = Layout::default().bytes();
        let short = &bytes[..bytes.len() - 1];
        assert_eq!(
            Nso::parse(short),
            Err(NsoError::OutOfFile {
                segment: "data",
                offset: 0x2100,
                size: 0x800,
                len: 0x28ff,
            })
        );
    }

    #[test]
    fn an_uncompressed_segment_has_the_same_size_in_the_file() {
        let mut bytes = Layout::default().bytes();
        // The file size of the read-only segment.
        bytes[0x64..0x68].copy_from_slice(&0x800_u32.to_le_bytes());
        assert_eq!(
            Nso::parse(&bytes),
            Err(NsoError::SizeMismatch {
                segment: "ro",
                file_size: 0x800,
                size: 0x1000,
            })
        );
    }

    #[test]
    fn a_compressed_segment_must_decompress_to_its_size() {
        let layout = Layout {
            compressed: 0b010,
            ..Layout::default()
        };
        let mut bytes = layout.bytes();
        // The size of the read-only segment.
        bytes[0x28..0x2c].copy_from_slice(&0x1001_u32.to_le_bytes());
        assert_eq!(
            Nso::parse(&bytes),
            Err(NsoError::Decompress {
                segment: "ro",
                error: SegmentError::Lz4(Lz4Error::WrongSize {
                    size: 0x1001,
                    actual: 0x1000
                }),
            })
        );
    }

    #[test]
    fn segments_are_aligned_and_in_order() {
        let layout = Layout {
            ro: (0x1800, vec![b'R'; 0x1000]),
            ..Layout::default()
        };
        assert_eq!(
            Nso::parse(&layout.bytes()),
            Err(NsoError::Unaligned {
                segment: "ro",
                offset: 0x1800
            })
        );
        let layout = Layout {
            text: (0x1000, vec![b'T'; 0x1000]),
            ..Layout::default()
        };
        assert_eq!(
            Nso::parse(&layout.bytes()),
            Err(NsoError::OutOfPlace {
                segment: "text",
                offset: 0x1000,
                minimum: 0,
            })
        );
        // The data segment overlaps the read-only segment.
        let layout = Layout {
            data: (0x1000, vec![b'D'; 0x800]),
            ..Layout::default()
        };
        assert_eq!(
            Nso::parse(&layout.bytes()),
            Err(NsoError::OutOfPlace {
                segment: "data",
                offset: 0x1000,
                minimum: 0x2000,
            })
        );
        // A gap between segments is allowed.
        let layout = Layout {
            data: (0x4000, vec![b'D'; 0x800]),
            ..Layout::default()
        };
        assert_eq!(Nso::parse(&layout.bytes()).unwrap().size(), 0x6000);
    }
}

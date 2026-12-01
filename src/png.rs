// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A PNG writer for RGBA images (PNG specification, W3C, third edition).
//!
//! The image data is not compressed: the zlib stream (RFC 1950) has only
//! stored deflate blocks (RFC 1951, section 3.2.4), and each row has the
//! filter type None. So a file is a little larger than its pixels.

/// The first bytes of a PNG file.
const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// The zlib header: deflate with a 32 KiB window (CMF 0x78), no preset
/// dictionary, and the check bits that make the header a multiple of 31
/// (FLG 0x01).
const ZLIB_HEADER: [u8; 2] = [0x78, 0x01];

/// The most bytes in a stored deflate block.
const STORED_BLOCK_SIZE: usize = 0xffff;

/// IHDR values: 8 bits for each sample, color type 6 (RGBA), deflate
/// compression (0), adaptive filtering (0), no interlace (0).
const BIT_DEPTH: u8 = 8;
const COLOR_TYPE_RGBA: u8 = 6;

/// The CRC-32 of ISO 3309 that PNG chunks end with (PNG specification,
/// annex D): the reflected polynomial 0xedb88320, over `parts` in order.
pub(crate) fn crc32(parts: &[&[u8]]) -> u32 {
    let table: [u32; 256] = std::array::from_fn(|byte| {
        (0..8).fold(byte as u32, |crc, _| match crc & 1 {
            1 => 0xedb8_8320 ^ crc >> 1,
            _ => crc >> 1,
        })
    });
    let crc = parts
        .iter()
        .flat_map(|part| part.iter())
        .fold(!0, |crc, &byte| {
            table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ crc >> 8
        });
    !crc
}

/// The Adler-32 checksum that a zlib stream ends with (RFC 1950).
fn adler32(bytes: &[u8]) -> u32 {
    const MODULUS: u32 = 65521;
    // 5552 bytes is the most that fit in u32 sums before the modulus.
    let (a, b) = bytes.chunks(5552).fold((1, 0), |(mut a, mut b), chunk| {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        (a % MODULUS, b % MODULUS)
    });
    b << 16 | a
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    png.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// A PNG file of a `width` by `height` image with the RGBA pixels
/// `pixels`, row by row. A PNG image has at least one pixel.
pub fn encode_rgba(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    assert!(
        width > 0 && height > 0,
        "a PNG image of {width} by {height}"
    );
    let row = width as usize * 4;
    assert_eq!(
        pixels.len(),
        row * height as usize,
        "the pixels of the image"
    );
    // Each row starts with its filter type: 0 (None).
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in pixels.chunks_exact(row) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut zlib = ZLIB_HEADER.to_vec();
    let count = raw.len().div_ceil(STORED_BLOCK_SIZE);
    for (index, block) in raw.chunks(STORED_BLOCK_SIZE).enumerate() {
        // BFINAL in bit 0, and BTYPE 00 (stored) in bits 1 and 2.
        zlib.push(u8::from(index + 1 == count));
        let length = block.len() as u16;
        zlib.extend_from_slice(&length.to_le_bytes());
        zlib.extend_from_slice(&(!length).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[BIT_DEPTH, COLOR_TYPE_RGBA, 0, 0, 0]);
    let mut png = SIGNATURE.to_vec();
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_known_values() {
        // The check value of CRC-32/ISO-HDLC, and the IEND CRC of every
        // PNG file.
        assert_eq!(crc32(&[b"123456789"]), 0xcbf4_3926);
        assert_eq!(crc32(&[b"IEND"]), 0xae42_6082);
        // The Adler-32 example of the Wikipedia article on Adler-32.
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(&[0xff; 100_000]), {
            let a = (1 + 0xff * 100_000_u64) % 65521;
            let b = (0..100_000_u64).map(|n| 1 + 0xff * (n + 1)).sum::<u64>() % 65521;
            (b << 16 | a) as u32
        });
    }

    /// Reads back the chunks of `png`, checking each CRC.
    fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert_eq!(png[..8], SIGNATURE);
        let mut rest = &png[8..];
        let mut chunks = Vec::new();
        while !rest.is_empty() {
            let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = rest[4..8].try_into().unwrap();
            let data = rest[8..8 + length].to_vec();
            let crc = u32::from_be_bytes(rest[8 + length..12 + length].try_into().unwrap());
            assert_eq!(crc, crc32(&[&kind, &data]));
            chunks.push((kind, data));
            rest = &rest[12 + length..];
        }
        chunks
    }

    /// Reads back a zlib stream of stored blocks.
    fn inflate_stored(zlib: &[u8]) -> Vec<u8> {
        assert_eq!(zlib[..2], ZLIB_HEADER);
        assert_eq!(u16::from_be_bytes([zlib[0], zlib[1]]) % 31, 0);
        let mut out = Vec::new();
        let mut rest = &zlib[2..];
        loop {
            let last = rest[0] & 1 == 1;
            assert_eq!(rest[0] >> 1, 0, "a stored block");
            let length = u16::from_le_bytes([rest[1], rest[2]]);
            assert_eq!(!length, u16::from_le_bytes([rest[3], rest[4]]));
            out.extend_from_slice(&rest[5..5 + length as usize]);
            rest = &rest[5 + length as usize..];
            if last {
                break;
            }
        }
        assert_eq!(rest, adler32(&out).to_be_bytes());
        out
    }

    #[test]
    fn an_image_round_trips() {
        // 300 by 70 pixels: 84 070 bytes of rows, in two stored blocks.
        let (width, height) = (300, 70);
        let pixels: Vec<u8> = (0..width * height * 4).map(|n| (n % 251) as u8).collect();
        let png = encode_rgba(width, height, &pixels);
        let chunks = chunks(&png);
        let kinds: Vec<&[u8; 4]> = chunks.iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [b"IHDR", b"IDAT", b"IEND"]);
        assert_eq!(chunks[0].1, [0, 0, 1, 44, 0, 0, 0, 70, 8, 6, 0, 0, 0]);
        let raw = inflate_stored(&chunks[1].1);
        let row = width as usize * 4;
        assert_eq!(raw.len(), (row + 1) * height as usize);
        for (y, line) in raw.chunks(row + 1).enumerate() {
            assert_eq!(line[0], 0, "the filter type of row {y}");
            assert_eq!(line[1..], pixels[y * row..(y + 1) * row]);
        }
    }
}

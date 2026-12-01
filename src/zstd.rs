// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! zstd decompression, of standard zstd frames and of ZBIC frames.
//!
//! ZBIC ([22.0.0+]) is zstd with another magic number ("ZBIC") and another
//! encoding of the FSE tables: NSO segments of Switch 2 programs use it
//! (`crate::nso`). The decoder is the zstd library of kinnay/zbic
//! (https://github.com/kinnay/zbic, GPL-2.0; its zstd files come from
//! Atmosphère). build.rs downloads it at the commit in pins.toml, and
//! compiles native/zstd.cpp once for each format.

use std::ffi::CStr;
use std::fmt;
use std::os::raw::{c_char, c_void};

/// The format of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zstd,
    Zbic,
}

/// Why a frame does not decompress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZstdError {
    /// The error of the decoder, for example "Unknown frame descriptor".
    Decoder(String),
    /// The frame decompresses to fewer bytes than the expected size.
    WrongSize { size: usize, actual: usize },
}

impl fmt::Display for ZstdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZstdError::Decoder(message) => write!(f, "zstd: {message}"),
            ZstdError::WrongSize { size, actual } => write!(
                f,
                "the zstd frame decompresses to {actual:#x} bytes, not {size:#x}"
            ),
        }
    }
}

impl std::error::Error for ZstdError {}

unsafe extern "C" {
    fn smac_zstd_decompress(
        dst: *mut c_void,
        dst_size: usize,
        src: *const c_void,
        src_size: usize,
    ) -> usize;
    fn smac_zstd_is_error(code: usize) -> u32;
    fn smac_zstd_error_name(code: usize) -> *const c_char;
    fn smac_zbic_decompress(
        dst: *mut c_void,
        dst_size: usize,
        src: *const c_void,
        src_size: usize,
    ) -> usize;
    fn smac_zbic_is_error(code: usize) -> u32;
    fn smac_zbic_error_name(code: usize) -> *const c_char;
}

/// Decompresses the frames in `frame`, which must decompress to `size`
/// bytes.
pub fn decompress(format: Format, frame: &[u8], size: usize) -> Result<Vec<u8>, ZstdError> {
    let mut output = vec![0; size];
    let result = decompress_into(format, &mut output, frame);
    if is_error(format, result) {
        return Err(ZstdError::Decoder(error_name(format, result)));
    }
    if result != size {
        return Err(ZstdError::WrongSize {
            size,
            actual: result,
        });
    }
    Ok(output)
}

/// Decompresses `frame` into `output`. Gives the number of bytes, or an
/// error code of the decoder.
fn decompress_into(format: Format, output: &mut [u8], frame: &[u8]) -> usize {
    let dst = output.as_mut_ptr().cast();
    let src = frame.as_ptr().cast();
    // SAFETY: the decoder writes at most `output.len()` bytes to `dst` and
    // reads at most `frame.len()` bytes from `src` (ZSTD_decompress in
    // zstd.h). Both slices live for the call.
    unsafe {
        match format {
            Format::Zstd => smac_zstd_decompress(dst, output.len(), src, frame.len()),
            Format::Zbic => smac_zbic_decompress(dst, output.len(), src, frame.len()),
        }
    }
}

fn is_error(format: Format, code: usize) -> bool {
    // SAFETY: ZSTD_isError takes any value and reads no memory.
    unsafe {
        match format {
            Format::Zstd => smac_zstd_is_error(code) != 0,
            Format::Zbic => smac_zbic_is_error(code) != 0,
        }
    }
}

fn error_name(format: Format, code: usize) -> String {
    // SAFETY: ZSTD_getErrorName gives a static string with a terminating
    // zero for any value (zstd.h).
    let name = unsafe {
        CStr::from_ptr(match format {
            Format::Zstd => smac_zstd_error_name(code),
            Format::Zbic => smac_zbic_error_name(code),
        })
    };
    name.to_string_lossy().into_owned()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    unsafe extern "C" {
        fn smac_zstd_compress_bound(size: usize) -> usize;
        fn smac_zstd_compress(
            dst: *mut c_void,
            dst_size: usize,
            src: *const c_void,
            src_size: usize,
            level: i32,
        ) -> usize;
        fn smac_zbic_compress_bound(size: usize) -> usize;
        fn smac_zbic_compress(
            dst: *mut c_void,
            dst_size: usize,
            src: *const c_void,
            src_size: usize,
            level: i32,
        ) -> usize;
    }

    /// `data` compressed in `format`, at level 3, the default of zstd.
    pub fn compress(format: Format, data: &[u8]) -> Vec<u8> {
        // SAFETY: ZSTD_compressBound reads no memory.
        let bound = unsafe {
            match format {
                Format::Zstd => smac_zstd_compress_bound(data.len()),
                Format::Zbic => smac_zbic_compress_bound(data.len()),
            }
        };
        let mut frame = vec![0; bound];
        let dst = frame.as_mut_ptr().cast();
        let src = data.as_ptr().cast();
        // SAFETY: the encoder writes at most `bound` bytes to `dst` and reads
        // `data.len()` bytes from `src`.
        let size = unsafe {
            match format {
                Format::Zstd => smac_zstd_compress(dst, bound, src, data.len(), 3),
                Format::Zbic => smac_zbic_compress(dst, bound, src, data.len(), 3),
            }
        };
        assert!(!is_error(format, size), "{}", error_name(format, size));
        frame.truncate(size);
        frame
    }

    /// Bytes that zstd compresses with FSE tables: text with repeats and
    /// numbers that change.
    pub fn sample() -> Vec<u8> {
        (0..4000)
            .flat_map(|i: u32| format!("line {i}: {} ", i * 7919 % 1013).into_bytes())
            .collect()
    }

    /// A frame of 80 bytes of text from the zstd command of Homebrew
    /// (v1.5.7, `zstd -19`): an encoder other than the one of the tests.
    const OTHER_ENCODER: [u8; 60] = [
        0x28, 0xb5, 0x2f, 0xfd, 0x04, 0x68, 0x7d, 0x01, 0x00, 0x92, 0x82, 0x09, 0x10, 0xc0, 0xeb,
        0x76, 0x2b, 0x82, 0x48, 0x9a, 0x13, 0x2d, 0xcb, 0x77, 0x5f, 0x07, 0x8e, 0x2d, 0x2c, 0xa0,
        0x21, 0x6d, 0x48, 0xee, 0x9a, 0x4a, 0xab, 0xea, 0xb6, 0x1b, 0xd9, 0x6e, 0xfa, 0xd1, 0x83,
        0x59, 0x8a, 0x77, 0x16, 0x01, 0x01, 0x00, 0xb0, 0x4a, 0x55, 0x06, 0x4b, 0xc0, 0xe8, 0x9a,
    ];

    #[test]
    fn a_zstd_frame_of_another_encoder_decompresses() {
        let text = "Hello from an independent zstd encoder. ".repeat(2);
        let expected = format!("{}\n", text.trim_end());
        let bytes = decompress(Format::Zstd, &OTHER_ENCODER, 80).unwrap();
        assert_eq!(bytes, expected.as_bytes());
    }

    #[test]
    fn each_format_decompresses_its_own_frames() {
        let data = sample();
        for format in [Format::Zstd, Format::Zbic] {
            let frame = compress(format, &data);
            assert!(frame.len() < data.len() / 2, "{format:?}");
            assert_eq!(decompress(format, &frame, data.len()).unwrap(), data);
        }
    }

    /// A ZBIC frame starts with "ZBIC" (ZSTD_MAGICNUMBER with
    /// ZSTD_ZBIC_SUPPORT in zstd.h of kinnay/zbic), a zstd frame with
    /// 0xfd2fb528.
    #[test]
    fn the_formats_have_their_magic_numbers_and_do_not_mix() {
        let data = sample();
        let zstd = compress(Format::Zstd, &data);
        let zbic = compress(Format::Zbic, &data);
        assert_eq!(zstd[..4], 0xfd2f_b528_u32.to_le_bytes());
        assert_eq!(zbic[..4], *b"ZBIC");
        assert!(matches!(
            decompress(Format::Zstd, &zbic, data.len()),
            Err(ZstdError::Decoder(_))
        ));
        assert!(matches!(
            decompress(Format::Zbic, &zstd, data.len()),
            Err(ZstdError::Decoder(_))
        ));
    }

    #[test]
    fn errors_name_the_problem() {
        let data = sample();
        let frame = compress(Format::Zbic, &data);
        let error = decompress(Format::Zbic, &frame[..frame.len() / 2], data.len()).unwrap_err();
        assert!(error.to_string().starts_with("zstd: "), "{error}");
        // The frame gives its size, and the buffer is too small for it.
        assert!(matches!(
            decompress(Format::Zbic, &frame, data.len() - 1),
            Err(ZstdError::Decoder(_))
        ));
        assert_eq!(
            decompress(Format::Zbic, &frame, data.len() + 1),
            Err(ZstdError::WrongSize {
                size: data.len() + 1,
                actual: data.len()
            })
        );
    }
}

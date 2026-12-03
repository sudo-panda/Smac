// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The shader translator: Ampere (SM86, the Volta+ 128-bit encoding)
//! graphics programs to Metal Shading Language.

pub mod decode;
pub mod sph;
pub mod word;

use std::fmt;

/// Why a program does not translate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderError {
    /// The shader program header is missing or not supported.
    Header(String),
    /// An instruction, or a form of it, is not supported. `offset` is the
    /// byte offset from the start of the program (the header is at 0).
    Unsupported {
        offset: u32,
        opcode: u16,
        what: String,
    },
    /// The code runs past the end of the program data.
    RunsPastEnd { offset: u32 },
}

impl fmt::Display for ShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShaderError::Header(what) => write!(f, "shader program header: {what}"),
            ShaderError::Unsupported {
                offset,
                opcode,
                what,
            } => write!(
                f,
                "unsupported shader instruction {opcode:#05x} at program offset {offset:#x}: \
                 {what}"
            ),
            ShaderError::RunsPastEnd { offset } => write!(
                f,
                "the shader code runs past the end of the program data at offset {offset:#x}"
            ),
        }
    }
}

impl std::error::Error for ShaderError {}

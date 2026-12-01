// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! set:sys, the system settings service: the firmware version.
//!
//! Horizon reads the firmware version from the file "file" of the system
//! data 0100000000000809 (SystemVersion). As the user chose, Smac makes
//! that file itself, from the Horizon version that it reports
//! (`crate::version`), with no version hash: it is a version struct, not
//! data of the firmware.

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};
use crate::version::HORIZON_VERSION;

/// The size of the firmware version struct (libnx set.h,
/// SetSysFirmwareVersion; Eden system_version.cpp, VersionFileHeader).
pub const FIRMWARE_VERSION_SIZE: usize = 0x100;

/// The offsets of the fields of the firmware version struct.
const REVISION_MINOR: usize = 5;
const PLATFORM: usize = 0x08;
const DISPLAY_VERSION: usize = 0x68;
const DISPLAY_TITLE: usize = 0x80;

/// The firmware version struct of Smac: the Horizon version, revision
/// 0.0, the platform "NX" (Eden api_version.h, PLATFORM_STRING), no
/// version hash, the version as text, and a title in the form of the
/// title of Eden ("NintendoSDK Firmware for NX <version>-<revision>").
pub fn firmware_version() -> [u8; FIRMWARE_VERSION_SIZE] {
    let mut bytes = [0; FIRMWARE_VERSION_SIZE];
    let version = HORIZON_VERSION;
    bytes[..3].copy_from_slice(&[version.major, version.minor, version.micro]);
    let text = format!("{}.{}.{}", version.major, version.minor, version.micro);
    let title = format!("NintendoSDK Firmware for NX {text}-0.0");
    for (offset, value) in [
        (PLATFORM, "NX"),
        (DISPLAY_VERSION, text.as_str()),
        (DISPLAY_TITLE, title.as_str()),
    ] {
        bytes[offset..offset + value.len()].copy_from_slice(value.as_bytes());
    }
    bytes
}

/// A session to set:sys.
#[derive(Default)]
pub struct SystemSettingsServer;

impl SystemSettingsServer {
    /// GetFirmwareVersion: the firmware version struct with revision_minor
    /// 0, as Eden notes that the console gives it
    /// (set/system_settings_server.cpp, GetFirmwareVersionImpl).
    fn firmware_version_1(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let mut bytes = firmware_version();
        bytes[REVISION_MINOR] = 0;
        write_version("GetFirmwareVersion", context, request, &bytes)
    }

    /// GetFirmwareVersion2: the firmware version struct.
    fn firmware_version_2(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        write_version("GetFirmwareVersion2", context, request, &firmware_version())
    }
}

impl Service for SystemSettingsServer {
    const NAME: &'static str = "set:sys";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 3,
            name: "GetFirmwareVersion",
            handler: SystemSettingsServer::firmware_version_1,
        },
        Command {
            id: 4,
            name: "GetFirmwareVersion2",
            handler: SystemSettingsServer::firmware_version_2,
        },
    ];
}

/// Writes `bytes` to the fixed-size pointer buffer of the request: the
/// receive list buffer that libnx gives for it (set.c,
/// _setsysGetFirmwareVersionImpl).
fn write_version(
    command: &str,
    context: &mut dyn Context,
    request: &Request,
    bytes: &[u8],
) -> Result<Reply, Error> {
    let buffer = request
        .receive_list
        .first()
        .filter(|buffer| buffer.size >= bytes.len() as u64)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "set:sys {command} without a receive list buffer of {:#x} bytes",
                bytes.len()
            ))
        })?;
    context.write(buffer.address, bytes)?;
    Ok(Reply::with_result(RESULT_SUCCESS))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields are at the offsets of libnx SetSysFirmwareVersion.
    #[test]
    fn the_firmware_version_has_the_horizon_version() {
        let bytes = firmware_version();
        assert_eq!(bytes[..8], [20, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(bytes[0x08..0x0b], *b"NX\0");
        // No version hash.
        assert!(bytes[0x28..0x68].iter().all(|&byte| byte == 0));
        assert_eq!(bytes[0x68..0x6f], *b"20.0.0\0");
        let title = b"NintendoSDK Firmware for NX 20.0.0-0.0\0";
        assert_eq!(bytes[0x80..0x80 + title.len()], *title);
    }
}

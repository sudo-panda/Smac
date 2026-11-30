// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Horizon version that Smac reports to programs.

/// A Horizon version: major.minor.micro.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HorizonVersion {
    pub major: u8,
    pub minor: u8,
    pub micro: u8,
}

impl HorizonVersion {
    /// The value of libnx MAKEHOSVERSION (nx/include/switch/runtime/hosversion.h):
    /// the major version in bits [23:16], the minor in [15:8], the micro in
    /// [7:0].
    pub const fn libnx_value(self) -> u32 {
        (self.major as u32) << 16 | (self.minor as u32) << 8 | self.micro as u32
    }
}

/// 20.0.0. The Switchbrew pages mark the Switch 2 changes as
/// "[S2] [20.0.0+]", so this is the first version whose behavior Smac
/// follows from the documentation.
pub const HORIZON_VERSION: HorizonVersion = HorizonVersion {
    major: 20,
    minor: 0,
    micro: 0,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libnx_value_has_one_byte_for_each_part() {
        let version = HorizonVersion {
            major: 0x12,
            minor: 0x34,
            micro: 0x56,
        };
        assert_eq!(version.libnx_value(), 0x12_3456);
        assert_eq!(HORIZON_VERSION.libnx_value(), 0x14_0000);
    }
}

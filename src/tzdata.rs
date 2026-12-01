// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The time zone database: the zone files (TZif, RFC 8536) of the IANA
//! tzdata release in pins.toml, which build.rs compiles with zic. The
//! time services read a zone by its location name, for example
//! "Europe/Berlin", as Horizon reads it from its time zone archive.

include!(concat!(env!("OUT_DIR"), "/tzdata.rs"));

/// The zone file of the location `name`.
pub fn zone(name: &str) -> Option<&'static [u8]> {
    ZONES
        .binary_search_by(|(zone, _)| (*zone).cmp(name))
        .ok()
        .map(|index| ZONES[index].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_are_tzif_files_by_location_name() {
        for name in ["UTC", "Etc/GMT+5", "Europe/Berlin", "America/New_York"] {
            let file = zone(name).unwrap_or_else(|| panic!("no {name}"));
            // zic -b fat writes version 2 files (RFC 8536, section 3.1).
            assert_eq!(file[..5], *b"TZif2", "{name}");
        }
        assert!(zone("Nowhere/Town").is_none());
        assert!(zone("europe/berlin").is_none());
        // The links of the backward file are zones too.
        assert_eq!(zone("US/Eastern"), zone("America/New_York"));
        assert!(ZONES.len() > 500, "{} zones", ZONES.len());
        assert!(ZONES.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn the_version_is_that_of_pins_toml() {
        let pins = include_str!("../pins.toml");
        let line = format!("version = \"{VERSION}\"");
        let table = &pins[pins.find("[tzdata]").unwrap()..];
        assert!(table.lines().any(|text| text == line), "{VERSION}");
    }
}

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// The key derivation, the cipher and the two layouts of the data are
// ported from amiitool (https://github.com/socram8888/amiitool: drbg.c,
// keygen.c and amiibo.c), under its license:
//
// (c) 2015-2017 Marcos Del Sol Vives
// (c) 2016      javiMaD
// (c) 2016      Michael Armbruster
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Amiibo dumps: the 540 bytes of the NTAG215 tag of a figure, which the
//! user dumped from their own figure.
//!
//! A dump from a figure is encrypted: its owner data (settings, nickname,
//! Mii, application area) is AES-128-CTR ciphertext, and two HMAC-SHA256
//! signatures cover the data and the tag. The UID and the amiibo ID are in
//! the clear. With the user's own amiibo keys (`key_retail.bin`, 160
//! bytes), Smac decrypts the dump and encrypts it again for writes, as
//! amiitool does; without them, only the clear fields can be read.
//!
//! A plain dump has the data decrypted and in the order of amiitool's
//! "internal" format (the order of yuzu NTAG215File), as `amiitool -d`
//! writes it: 520 bytes, then the rest of the tag as it was. Smac reads it
//! without keys and writes it back plain.
//!
//! `Amiibo` keeps the data in the plain order in both cases.

use aes::Aes128;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// The size of the data that the keys cover (amiitool NFC3D_AMIIBO_SIZE).
pub const DATA_SIZE: usize = 520;

/// The size of a whole NTAG215 tag, with the configuration pages after
/// the data.
pub const TAG_SIZE: usize = 540;

/// The largest size of a dump: a whole tag and the 32 bytes of its
/// signature, as yuzu takes it (virtual_amiibo.h,
/// AmiiboSizeWithSignature).
pub const DUMP_MAX_SIZE: usize = TAG_SIZE + 0x20;

/// The size of the amiibo keys: a key for the data and a key for the tag
/// (amiitool nfc3d_amiibo_keys).
pub const KEYS_SIZE: usize = 160;

/// The static lock bytes and the capability container of an NTAG215 tag
/// of an amiibo, the constants that yuzu checks (amiibo_crypto.cpp,
/// IsAmiiboValid: 0xE00F and 0xEEFF10F1 in little-endian order).
const STATIC_LOCK: [u8; 2] = [0x0f, 0xe0];
const CAPABILITY_CONTAINER: [u8; 4] = [0xf1, 0x10, 0xff, 0xee];

// Offsets in the plain order (amiitool amiibo.c).
const PLAIN_STATIC_LOCK: usize = 0x002;
const PLAIN_CAPABILITY_CONTAINER: usize = 0x004;
const DATA_HMAC: usize = 0x008;
const WRITE_COUNTER: usize = 0x029;
const CIPHER_START: usize = 0x02c;
const CIPHER_SIZE: usize = 0x188;
const TAG_HMAC: usize = 0x1b4;
const UID: usize = 0x1d4;
const AMIIBO_ID: usize = 0x1dc;
const KEYGEN_SALT: usize = 0x1e8;

// Offsets of the owner data in the plain order (yuzu nfp_types.h,
// NTAG215File).
const VERSION: usize = 0x02b;
const SETTINGS: usize = 0x02c;
const WRITE_DATE: usize = 0x032;
const OWNER_MII: usize = 0x04c;
const APPLICATION_ID: usize = 0x0ac;
const APPLICATION_WRITE_COUNTER: usize = 0x0b4;
const APPLICATION_AREA_ID: usize = 0x0b6;
const APPLICATION_ID_BYTE: usize = 0x0ba;
const UNKNOWN: usize = 0x0bb;
const MII_EXTENSION: usize = 0x0bc;
const UNKNOWN2: usize = 0x0c4;
const REGISTER_INFO_CRC: usize = 0x0d8;
const APPLICATION_AREA: usize = 0x0dc;

/// The size of an application area.
pub const APPLICATION_AREA_SIZE: usize = 0xd8;

/// The flag of the settings for an application area that exists (yuzu
/// Settings, appdata_initialized).
const APPLICATION_AREA_EXISTS: u8 = 1 << 5;

/// The bit of an application ID where yuzu keeps the version of the
/// application area, and the version of a Switch application area (yuzu
/// nfp_types.h, application_id_version_offset and AppAreaVersion).
const APPLICATION_ID_VERSION_OFFSET: u32 = 0x1c;
const SWITCH_APPLICATION_AREA: u64 = 3;

// Offsets in the order of the tag.
const TAG_STATIC_LOCK: usize = 0x00a;
const TAG_CAPABILITY_CONTAINER: usize = 0x00c;

/// The parts of the data that move between the order of the tag and the
/// plain order: the offset in the tag, the offset in the plain order, and
/// the size (amiitool nfc3d_amiibo_tag_to_internal).
const MOVES: [(usize, usize, usize); 7] = [
    (0x008, 0x000, 0x008),
    (0x080, 0x008, 0x020),
    (0x010, 0x028, 0x024),
    (0x0a0, 0x04c, 0x168),
    (0x034, 0x1b4, 0x020),
    (0x000, 0x1d4, 0x008),
    (0x054, 0x1dc, 0x02c),
];

/// The data of `tag`, in the order of the tag, in the plain order.
fn tag_to_plain(tag: &[u8; DATA_SIZE]) -> [u8; DATA_SIZE] {
    let mut plain = [0; DATA_SIZE];
    for (from, to, size) in MOVES {
        plain[to..to + size].copy_from_slice(&tag[from..from + size]);
    }
    plain
}

/// The data of `plain`, in the plain order, in the order of the tag.
fn plain_to_tag(plain: &[u8; DATA_SIZE]) -> [u8; DATA_SIZE] {
    let mut tag = [0; DATA_SIZE];
    for (to, from, size) in MOVES {
        tag[to..to + size].copy_from_slice(&plain[from..from + size]);
    }
    tag
}

/// One of the two amiibo keys (amiitool nfc3d_keygen_masterkeys).
#[derive(Clone)]
struct MasterKey {
    hmac_key: [u8; 16],
    /// The type string, up to its NUL, which the seed includes.
    type_string: Vec<u8>,
    magic: Vec<u8>,
    xor_pad: [u8; 32],
}

impl MasterKey {
    /// The key in the 80 bytes `bytes`: the HMAC key (16 bytes), the type
    /// string (14), a reserved byte, the size of the magic bytes (at most
    /// 16), the magic bytes (16), and the XOR pad (32).
    fn parse(bytes: &[u8]) -> Result<MasterKey, String> {
        let magic_size = usize::from(bytes[31]);
        if magic_size > 16 {
            return Err(format!("a key has {magic_size} magic bytes, more than 16"));
        }
        let type_string = &bytes[16..30];
        let end = type_string
            .iter()
            .position(|&byte| byte == 0)
            .map_or(type_string.len(), |nul| nul + 1);
        Ok(MasterKey {
            hmac_key: bytes[..16].try_into().unwrap(),
            type_string: type_string[..end].to_vec(),
            magic: bytes[32..32 + magic_size].to_vec(),
            xor_pad: bytes[48..80].try_into().unwrap(),
        })
    }

    /// The keys of the dump with the plain data `plain` (amiitool
    /// nfc3d_amiibo_calc_seed, nfc3d_keygen_prepare_seed and nfc3d_keygen):
    /// the seed of the dump is the write counter, 14 zeros, the UID twice
    /// and the salt; the key prepares it with its type string, magic bytes
    /// and XOR pad, and its DRBG gives the keys.
    fn derive(&self, plain: &[u8; DATA_SIZE]) -> DerivedKeys {
        let mut base = [0; 64];
        base[..2].copy_from_slice(&plain[WRITE_COUNTER..WRITE_COUNTER + 2]);
        base[0x10..0x18].copy_from_slice(&plain[UID..UID + 8]);
        base[0x18..0x20].copy_from_slice(&plain[UID..UID + 8]);
        base[0x20..0x40].copy_from_slice(&plain[KEYGEN_SALT..KEYGEN_SALT + 0x20]);
        let mut seed = self.type_string.clone();
        seed.extend_from_slice(&base[..16 - self.magic.len()]);
        seed.extend_from_slice(&self.magic);
        seed.extend_from_slice(&base[0x10..0x20]);
        seed.extend(base[0x20..].iter().zip(&self.xor_pad).map(|(a, b)| a ^ b));
        let bytes = drbg(&self.hmac_key, &seed, 48);
        DerivedKeys {
            aes_key: bytes[..16].try_into().unwrap(),
            aes_iv: bytes[16..32].try_into().unwrap(),
            hmac_key: bytes[32..].try_into().unwrap(),
        }
    }
}

/// The keys of one dump (amiitool nfc3d_keygen_derivedkeys).
struct DerivedKeys {
    aes_key: [u8; 16],
    aes_iv: [u8; 16],
    hmac_key: [u8; 16],
}

type HmacSha256 = Hmac<Sha256>;

/// The HMAC-SHA256 of the `parts` with `key`.
fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC takes any key");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// `size` bytes of the DRBG of amiitool (drbg.c): HMAC-SHA256 with
/// `hmac_key` of a big-endian 16-bit counter, from 0, and `seed`.
fn drbg(hmac_key: &[u8], seed: &[u8], size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size + 32);
    let mut counter: u16 = 0;
    while bytes.len() < size {
        bytes.extend_from_slice(&hmac(hmac_key, &[&counter.to_be_bytes(), seed]));
        counter += 1;
    }
    bytes.truncate(size);
    bytes
}

/// Encrypts or decrypts the plain data `input` (amiitool
/// nfc3d_amiibo_cipher): AES-128-CTR over the owner data, and the clear
/// fields copied; the two signatures are zeros.
fn cipher(keys: &DerivedKeys, input: &[u8; DATA_SIZE]) -> [u8; DATA_SIZE] {
    let mut output = [0; DATA_SIZE];
    let range = CIPHER_START..CIPHER_START + CIPHER_SIZE;
    output[range.clone()].copy_from_slice(&input[range.clone()]);
    let mut stream = Ctr128BE::<Aes128>::new_from_slices(&keys.aes_key, &keys.aes_iv)
        .expect("AES-128 takes 16-byte keys and IVs");
    stream.apply_keystream(&mut output[range]);
    output[..DATA_HMAC].copy_from_slice(&input[..DATA_HMAC]);
    output[0x028..CIPHER_START].copy_from_slice(&input[0x028..CIPHER_START]);
    output[UID..].copy_from_slice(&input[UID..]);
    output
}

/// The user's amiibo keys.
#[derive(Clone)]
pub struct Keys {
    data: MasterKey,
    tag: MasterKey,
}

impl Keys {
    /// The keys in `bytes`, the contents of `key_retail.bin`: the data key,
    /// then the tag key (amiitool nfc3d_amiibo_load_keys).
    pub fn parse(bytes: &[u8]) -> Result<Keys, String> {
        if bytes.len() != KEYS_SIZE {
            return Err(format!(
                "amiibo keys have {KEYS_SIZE} bytes, not {}",
                bytes.len()
            ));
        }
        Ok(Keys {
            data: MasterKey::parse(&bytes[..80])?,
            tag: MasterKey::parse(&bytes[80..])?,
        })
    }

    /// The plain data of the encrypted data `tag`, in the order of the tag,
    /// if both signatures match (amiitool nfc3d_amiibo_unpack).
    fn unpack(&self, tag: &[u8; DATA_SIZE]) -> Result<[u8; DATA_SIZE], String> {
        let internal = tag_to_plain(tag);
        let data_keys = self.data.derive(&internal);
        let tag_keys = self.tag.derive(&internal);
        let mut plain = cipher(&data_keys, &internal);
        // The data signature covers the tag signature.
        let tag_hmac = hmac(&tag_keys.hmac_key, &[&plain[UID..UID + 0x34]]);
        plain[TAG_HMAC..TAG_HMAC + 32].copy_from_slice(&tag_hmac);
        let data_hmac = hmac(&data_keys.hmac_key, &[&plain[WRITE_COUNTER..]]);
        plain[DATA_HMAC..DATA_HMAC + 32].copy_from_slice(&data_hmac);
        if plain[DATA_HMAC..DATA_HMAC + 32] != internal[DATA_HMAC..DATA_HMAC + 32]
            || plain[TAG_HMAC..TAG_HMAC + 32] != internal[TAG_HMAC..TAG_HMAC + 32]
        {
            return Err(
                "the signatures of the amiibo do not match: the dump is damaged, or \
                        the amiibo keys are wrong"
                    .into(),
            );
        }
        Ok(plain)
    }

    /// The encrypted data, in the order of the tag, of the plain data
    /// `plain`, with new signatures (amiitool nfc3d_amiibo_pack).
    fn pack(&self, plain: &[u8; DATA_SIZE]) -> [u8; DATA_SIZE] {
        let tag_keys = self.tag.derive(plain);
        let data_keys = self.data.derive(plain);
        let tag_hmac = hmac(&tag_keys.hmac_key, &[&plain[UID..UID + 0x34]]);
        let data_hmac = hmac(
            &data_keys.hmac_key,
            &[&plain[WRITE_COUNTER..TAG_HMAC], &tag_hmac, &plain[UID..]],
        );
        let mut cipher = cipher(&data_keys, plain);
        cipher[TAG_HMAC..TAG_HMAC + 32].copy_from_slice(&tag_hmac);
        cipher[DATA_HMAC..DATA_HMAC + 32].copy_from_slice(&data_hmac);
        plain_to_tag(&cipher)
    }
}

/// How a dump keeps its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// As on the figure: in the order of the tag, encrypted.
    Encrypted,
    /// Decrypted, in the plain order.
    Plain,
}

/// An amiibo from a dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Amiibo {
    /// The data in the plain order. Without keys, the owner data of an
    /// encrypted dump stays encrypted.
    data: [u8; DATA_SIZE],
    /// The bytes of the dump after the data: the configuration pages.
    rest: Vec<u8>,
    format: Format,
    /// True if the owner data is readable: a plain dump, or an encrypted
    /// dump with the keys.
    readable: bool,
}

impl Amiibo {
    /// The amiibo of the dump `bytes`, of 520 to 572 bytes, with the
    /// user's amiibo `keys` if there are any.
    pub fn load(bytes: &[u8], keys: Option<&Keys>) -> Result<Amiibo, String> {
        if !(DATA_SIZE..=DUMP_MAX_SIZE).contains(&bytes.len()) {
            return Err(format!(
                "an amiibo dump has {DATA_SIZE} to {DUMP_MAX_SIZE} bytes, not {}",
                bytes.len()
            ));
        }
        let (data, rest) = bytes.split_at(DATA_SIZE);
        let data: &[u8; DATA_SIZE] = data.try_into().unwrap();
        let has =
            |offset: usize, constant: &[u8]| &data[offset..offset + constant.len()] == constant;
        let format = if has(TAG_STATIC_LOCK, &STATIC_LOCK)
            && has(TAG_CAPABILITY_CONTAINER, &CAPABILITY_CONTAINER)
        {
            Format::Encrypted
        } else if has(PLAIN_STATIC_LOCK, &STATIC_LOCK)
            && has(PLAIN_CAPABILITY_CONTAINER, &CAPABILITY_CONTAINER)
        {
            Format::Plain
        } else {
            return Err("the file is not an amiibo dump: its NTAG215 constants are missing".into());
        };
        let (data, readable) = match (format, keys) {
            (Format::Plain, _) => (*data, true),
            (Format::Encrypted, Some(keys)) => (keys.unpack(data)?, true),
            (Format::Encrypted, None) => (tag_to_plain(data), false),
        };
        Ok(Amiibo {
            data,
            rest: rest.to_vec(),
            format,
            readable,
        })
    }

    /// The dump of the amiibo in its format: encrypted again with `keys`,
    /// with new signatures, or plain.
    pub fn save(&self, keys: Option<&Keys>) -> Result<Vec<u8>, String> {
        let data = match (self.format, keys) {
            (Format::Plain, _) => self.data,
            (Format::Encrypted, Some(keys)) if self.readable => keys.pack(&self.data),
            (Format::Encrypted, _) => {
                return Err("an encrypted amiibo dump needs the amiibo keys to be written".into());
            }
        };
        let mut bytes = data.to_vec();
        bytes.extend_from_slice(&self.rest);
        Ok(bytes)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// True if the owner data is readable.
    pub fn readable(&self) -> bool {
        self.readable
    }

    /// The 7 bytes of the UID: UID0 to UID2, then UID3 to UID6, without the
    /// check byte BCC0 between them.
    pub fn uid(&self) -> [u8; 7] {
        let uid = &self.data[UID..UID + 8];
        [uid[0], uid[1], uid[2], uid[4], uid[5], uid[6], uid[7]]
    }

    /// The 8 bytes of the amiibo ID: the character, the variant, the
    /// figure type, the model number, the series and the tag type.
    pub fn amiibo_id(&self) -> [u8; 8] {
        self.data[AMIIBO_ID..AMIIBO_ID + 8].try_into().unwrap()
    }

    fn u16_at(&self, offset: usize) -> u16 {
        u16::from_be_bytes([self.data[offset], self.data[offset + 1]])
    }

    /// The version of the amiibo data.
    pub fn version(&self) -> u8 {
        self.data[VERSION]
    }

    /// The date of the last write: year, month and day, from its packed
    /// form (yuzu AmiiboDate: the year from 2000 in bits 9 to 15, the month
    /// in bits 5 to 8, the day in bits 0 to 4), or 2000-01-01 for a date
    /// that is not valid, as yuzu gives it (GetWriteDate).
    pub fn write_date(&self) -> (u16, u8, u8) {
        let raw = self.u16_at(WRITE_DATE);
        let (year, month, day) = (
            2000 + (raw >> 9),
            (raw >> 5 & 0xf) as u8,
            (raw & 0x1f) as u8,
        );
        match (1..=12).contains(&month) && (1..=31).contains(&day) {
            true => (year, month, day),
            false => (2000, 1, 1),
        }
    }

    /// The number of writes of the application area.
    pub fn application_write_counter(&self) -> u16 {
        self.u16_at(APPLICATION_WRITE_COUNTER)
    }

    /// The access ID of the application area, if it exists.
    pub fn application_area_id(&self) -> Option<u32> {
        let id = u32::from_be_bytes(
            self.data[APPLICATION_AREA_ID..APPLICATION_AREA_ID + 4]
                .try_into()
                .unwrap(),
        );
        (self.data[SETTINGS] & APPLICATION_AREA_EXISTS != 0).then_some(id)
    }

    /// The application area.
    pub fn application_area(&self) -> &[u8] {
        &self.data[APPLICATION_AREA..APPLICATION_AREA + APPLICATION_AREA_SIZE]
    }

    /// Writes `bytes`, at most `APPLICATION_AREA_SIZE`, to the start of the
    /// application area, and zeros after them, and counts the write, up to
    /// 0xffff (yuzu SetApplicationArea and counter_limit). yuzu fills the
    /// rest with random bytes.
    pub fn set_application_area(&mut self, bytes: &[u8]) {
        let area = &mut self.data[APPLICATION_AREA..APPLICATION_AREA + APPLICATION_AREA_SIZE];
        area.fill(0);
        area[..bytes.len()].copy_from_slice(bytes);
        let count = self.application_write_counter().saturating_add(1);
        self.data[APPLICATION_WRITE_COUNTER..APPLICATION_WRITE_COUNTER + 2]
            .copy_from_slice(&count.to_be_bytes());
    }

    /// Makes the application area of the program with the program ID
    /// `program_id` with the access ID `access_id` and `bytes`, as yuzu
    /// RecreateApplicationArea does: the application ID without its
    /// version nibble and with the version of a Switch application area,
    /// the nibble apart, the flag of the area, and the CRC of the register
    /// info.
    pub fn create_application_area(&mut self, access_id: u32, bytes: &[u8], program_id: u64) {
        self.set_application_area(bytes);
        let nibble = 0xf << APPLICATION_ID_VERSION_OFFSET;
        self.data[APPLICATION_ID_BYTE] = (program_id >> APPLICATION_ID_VERSION_OFFSET & 0xf) as u8;
        let application_id =
            program_id & !nibble | SWITCH_APPLICATION_AREA << APPLICATION_ID_VERSION_OFFSET;
        self.data[APPLICATION_ID..APPLICATION_ID + 8]
            .copy_from_slice(&application_id.to_be_bytes());
        self.data[SETTINGS] |= APPLICATION_AREA_EXISTS;
        self.data[APPLICATION_AREA_ID..APPLICATION_AREA_ID + 4]
            .copy_from_slice(&access_id.to_be_bytes());
        self.data[UNKNOWN] = 0;
        self.data[UNKNOWN2..REGISTER_INFO_CRC].fill(0);
        // yuzu UpdateRegisterInfoCrc: the CRC-32 of the owner Mii, the
        // nibble, the unknown byte, the Mii extension and the unknown words.
        let crc = crate::png::crc32(&[
            &self.data[OWNER_MII..APPLICATION_ID],
            &self.data[APPLICATION_ID_BYTE..MII_EXTENSION],
            &self.data[MII_EXTENSION..REGISTER_INFO_CRC],
        ]);
        self.data[REGISTER_INFO_CRC..REGISTER_INFO_CRC + 4].copy_from_slice(&crc.to_be_bytes());
    }

    /// Counts a write of the amiibo, as yuzu Flush and amiitool
    /// (nfc3d_amiibo_copy_app_data) count it. The counter goes back to 0
    /// after 0xffff, as the u16 of yuzu does. yuzu also sets the date of
    /// the write and a CRC of the settings, from data that it does not
    /// know; Smac keeps them, as amiitool does.
    pub fn count_write(&mut self) {
        let count = self.u16_at(WRITE_COUNTER).wrapping_add(1);
        self.data[WRITE_COUNTER..WRITE_COUNTER + 2].copy_from_slice(&count.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys for the tests, made in code: they are not the amiibo keys, and
    /// the cipher works the same with any keys.
    fn test_keys() -> Keys {
        let mut bytes: Vec<u8> = (0..KEYS_SIZE).map(|i| (i * 7 + 3) as u8).collect();
        for (key, name, magic_size) in [
            (0, &b"test data key\0"[..], 14),
            (80, &b"test tag key\0\0"[..], 16),
        ] {
            bytes[key + 16..key + 30].copy_from_slice(name);
            bytes[key + 31] = magic_size;
        }
        Keys::parse(&bytes).unwrap()
    }

    /// A plain amiibo made in code: the NTAG215 constants, a UID, an amiibo
    /// ID, a salt, and owner data.
    fn test_plain() -> [u8; DATA_SIZE] {
        let mut plain: [u8; DATA_SIZE] = std::array::from_fn(|i| (i * 13 + 1) as u8);
        plain[PLAIN_STATIC_LOCK..PLAIN_STATIC_LOCK + 2].copy_from_slice(&STATIC_LOCK);
        plain[PLAIN_CAPABILITY_CONTAINER..PLAIN_CAPABILITY_CONTAINER + 4]
            .copy_from_slice(&CAPABILITY_CONTAINER);
        plain[UID..UID + 8].copy_from_slice(&[0x04, 0x11, 0x22, 0xbb, 0x33, 0x44, 0x55, 0x66]);
        plain[AMIIBO_ID..AMIIBO_ID + 8]
            .copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x02]);
        plain
    }

    /// The two orders of the data hold the same bytes.
    #[test]
    fn the_orders_of_the_data_are_inverse() {
        let plain = test_plain();
        let tag = plain_to_tag(&plain);
        assert_eq!(tag_to_plain(&tag), plain);
        // The UID is at the start of the tag, and the amiibo ID at 0x54.
        assert_eq!(tag[..8], plain[UID..UID + 8]);
        assert_eq!(tag[0x54..0x5c], plain[AMIIBO_ID..AMIIBO_ID + 8]);
    }

    /// The DRBG gives the HMAC of the counter and the seed, 32 bytes for
    /// each value of the counter.
    #[test]
    fn the_drbg_counts_its_blocks() {
        let bytes = drbg(b"key", b"seed", 48);
        assert_eq!(bytes[..32], hmac(b"key", &[&[0, 0], b"seed"]));
        assert_eq!(bytes[32..], hmac(b"key", &[&[0, 1], b"seed"])[..16]);
    }

    /// An encrypted dump decrypts to the plain data with its signatures,
    /// and encrypts to the same dump; the rest of the tag stays.
    #[test]
    fn encrypted_dumps_decrypt_and_encrypt_again() {
        let keys = test_keys();
        let mut tag = keys.pack(&test_plain()).to_vec();
        tag.extend_from_slice(&[0xaa; 20]);
        // The owner data is ciphertext.
        assert_ne!(
            tag_to_plain(tag[..DATA_SIZE].try_into().unwrap())[0x100..0x110],
            test_plain()[0x100..0x110]
        );
        let amiibo = Amiibo::load(&tag, Some(&keys)).unwrap();
        assert_eq!(
            (amiibo.format(), amiibo.readable()),
            (Format::Encrypted, true)
        );
        let plain = test_plain();
        assert_eq!(
            amiibo.data[CIPHER_START..TAG_HMAC],
            plain[CIPHER_START..TAG_HMAC]
        );
        assert_eq!(amiibo.uid(), [0x04, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(amiibo.amiibo_id(), [1, 2, 3, 4, 5, 6, 7, 2]);
        assert_eq!(amiibo.save(Some(&keys)).unwrap(), tag);
        assert_eq!(
            amiibo.save(None).unwrap_err(),
            "an encrypted amiibo dump needs the amiibo keys to be written"
        );
    }

    /// A changed byte, or other keys, breaks the signatures.
    #[test]
    fn wrong_signatures_are_errors() {
        let keys = test_keys();
        let mut tag = keys.pack(&test_plain());
        tag[0xa0] ^= 1;
        let error = Amiibo::load(&tag, Some(&keys)).unwrap_err();
        assert!(
            error.starts_with("the signatures of the amiibo do not match"),
            "{error}"
        );
        let tag = keys.pack(&test_plain());
        let mut other = test_keys();
        other.data.hmac_key[0] ^= 1;
        assert!(Amiibo::load(&tag, Some(&other)).is_err());
    }

    /// Without keys, an encrypted dump gives its clear fields only.
    #[test]
    fn encrypted_dumps_without_keys_give_their_clear_fields() {
        let tag = test_keys().pack(&test_plain());
        let amiibo = Amiibo::load(&tag, None).unwrap();
        assert!(!amiibo.readable());
        assert_eq!(amiibo.uid(), [0x04, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(amiibo.amiibo_id(), [1, 2, 3, 4, 5, 6, 7, 2]);
    }

    /// A plain dump loads without keys and saves as it was, also with the
    /// rest of the tag and its signature.
    #[test]
    fn plain_dumps_need_no_keys() {
        let mut bytes = test_plain().to_vec();
        bytes.extend_from_slice(&[0x55; 52]);
        let amiibo = Amiibo::load(&bytes, None).unwrap();
        assert_eq!((amiibo.format(), amiibo.readable()), (Format::Plain, true));
        assert_eq!(amiibo.save(None).unwrap(), bytes);
    }

    /// The owner data: a new application area has its ID, bytes, counter,
    /// application ID and CRC; a write changes the bytes and counts; a
    /// flush counts the writes of the amiibo; the write date comes from its
    /// packed form.
    #[test]
    fn application_areas_are_made_and_written() {
        let mut amiibo = Amiibo::load(&test_plain(), None).unwrap();
        amiibo.data[SETTINGS] = 0;
        amiibo.data[APPLICATION_WRITE_COUNTER..APPLICATION_WRITE_COUNTER + 2].fill(0);
        assert_eq!(amiibo.application_area_id(), None);
        amiibo.create_application_area(0x1234_5678, b"hello", 0x0100_0000_1234_5000);
        assert_eq!(amiibo.application_area_id(), Some(0x1234_5678));
        assert_eq!(&amiibo.application_area()[..6], b"hello\0");
        assert_eq!(amiibo.application_write_counter(), 1);
        // The version nibble of the program ID, 1, apart; 3 in its place.
        assert_eq!(amiibo.data[APPLICATION_ID_BYTE], 1);
        assert_eq!(
            amiibo.data[APPLICATION_ID..APPLICATION_ID + 8],
            0x0100_0000_3234_5000_u64.to_be_bytes()
        );
        let crc = crate::png::crc32(&[&amiibo.data[0x4c..0xac], &amiibo.data[0xba..0xd8]]);
        assert_eq!(amiibo.data[0xd8..0xdc], crc.to_be_bytes());
        amiibo.set_application_area(b"hi");
        assert_eq!(&amiibo.application_area()[..6], b"hi\0\0\0\0");
        assert_eq!(amiibo.application_write_counter(), 2);
        let writes = amiibo.u16_at(WRITE_COUNTER);
        amiibo.count_write();
        assert_eq!(amiibo.u16_at(WRITE_COUNTER), writes.wrapping_add(1));
        // 2024-07-15: 24 << 9 | 7 << 5 | 15.
        amiibo.data[WRITE_DATE..WRITE_DATE + 2]
            .copy_from_slice(&(24_u16 << 9 | 7 << 5 | 15).to_be_bytes());
        assert_eq!(amiibo.write_date(), (2024, 7, 15));
        amiibo.data[WRITE_DATE..WRITE_DATE + 2].fill(0);
        assert_eq!(amiibo.write_date(), (2000, 1, 1));
    }

    /// Other files, sizes and keys are errors that say what is wrong.
    #[test]
    fn bad_files_are_errors() {
        assert_eq!(
            Amiibo::load(&[0; 100], None).unwrap_err(),
            "an amiibo dump has 520 to 572 bytes, not 100"
        );
        assert_eq!(
            Amiibo::load(&[0; 540], None).unwrap_err(),
            "the file is not an amiibo dump: its NTAG215 constants are missing"
        );
        assert_eq!(
            Keys::parse(&[0; 10]).err().unwrap(),
            "amiibo keys have 160 bytes, not 10"
        );
        let mut bytes = [0; KEYS_SIZE];
        bytes[31] = 17;
        assert_eq!(
            Keys::parse(&bytes).err().unwrap(),
            "a key has 17 magic bytes, more than 16"
        );
    }
}

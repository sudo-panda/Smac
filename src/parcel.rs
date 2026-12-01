// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Android parcels, as the binder of vi sends them (libnx
//! display/parcel.c; Ryujinx Services/SurfaceFlinger/Parcel.cs).
//!
//! A parcel is a header of four u32 values (the payload size and offset,
//! and the objects size and offset), then the payload and the objects.
//! Each value of the payload takes a multiple of 4 bytes.

use crate::hv::Error;

/// The size of the parcel header.
pub const HEADER_SIZE: usize = 0x10;

fn malformed(what: &str) -> Error {
    Error::Unsupported(format!("a binder parcel with {what}"))
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Reads the payload of a parcel, value by value.
pub struct ParcelReader<'a> {
    payload: &'a [u8],
    position: usize,
}

impl<'a> ParcelReader<'a> {
    /// A reader of the payload of `parcel`. Gives an error if the header
    /// names bytes outside `parcel`.
    pub fn new(parcel: &'a [u8]) -> Result<ParcelReader<'a>, Error> {
        if parcel.len() < HEADER_SIZE {
            return Err(malformed(&format!("{} bytes", parcel.len())));
        }
        let size = u32_at(parcel, 0) as usize;
        let offset = u32_at(parcel, 4) as usize;
        let payload = offset
            .checked_add(size)
            .and_then(|end| parcel.get(offset..end))
            .ok_or_else(|| malformed(&format!("a payload of {size:#x} bytes at {offset:#x}")))?;
        Ok(ParcelReader {
            payload,
            position: 0,
        })
    }

    /// The next `size` bytes, and the padding after them to a multiple of
    /// 4 bytes.
    pub fn read_bytes(&mut self, size: usize) -> Result<&'a [u8], Error> {
        let bytes = self
            .payload
            .get(self.position..)
            .and_then(|rest| rest.get(..size))
            .ok_or_else(|| {
                malformed(&format!(
                    "a read of {size:#x} bytes at {:#x} after its end",
                    self.position
                ))
            })?;
        self.position += size.next_multiple_of(4);
        Ok(bytes)
    }

    pub fn read_i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    pub fn read_u32(&mut self) -> Result<u32, Error> {
        Ok(self.read_i32()? as u32)
    }

    /// An interface token: the strict mode policy, then the name as a
    /// String16 (its length in characters, then the characters and a null
    /// character, two bytes each). The policy does not matter: libnx writes
    /// 0x100 (parcelWriteInterfaceToken), and Ryujinx ignores it
    /// (Parcel.ReadInterfaceToken).
    pub fn read_interface_token(&mut self) -> Result<String, Error> {
        self.read_i32()?;
        let length = self.read_i32()?;
        let length = usize::try_from(length)
            .map_err(|_| malformed(&format!("an interface token of length {length}")))?;
        let bytes = self.read_bytes((length + 1) * 2)?;
        let (units, _) = bytes.as_chunks::<2>();
        let units: Vec<u16> = units[..length]
            .iter()
            .map(|&unit| u16::from_le_bytes(unit))
            .collect();
        String::from_utf16(&units).map_err(|_| malformed("an interface token that is not UTF-16"))
    }

    /// A flattened object: its size, its number of file descriptors (0),
    /// and its bytes (libnx parcelReadFlattenedObject).
    pub fn read_flattened(&mut self) -> Result<&'a [u8], Error> {
        let size = self.read_i32()?;
        let fds = self.read_i32()?;
        if fds != 0 {
            return Err(malformed(&format!(
                "a flattened object with {fds} file descriptors"
            )));
        }
        let size =
            usize::try_from(size).map_err(|_| malformed(&format!("an object of size {size}")))?;
        self.read_bytes(size)
    }
}

/// Writes a parcel without objects.
#[derive(Debug, Default)]
pub struct ParcelWriter {
    payload: Vec<u8>,
}

impl ParcelWriter {
    /// Writes `bytes`, and zeros after them to a multiple of 4 bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.payload.extend_from_slice(bytes);
        self.payload
            .resize(self.payload.len().next_multiple_of(4), 0);
    }

    pub fn write_i32(&mut self, value: i32) {
        self.write_bytes(&value.to_le_bytes());
    }

    pub fn write_u32(&mut self, value: u32) {
        self.write_bytes(&value.to_le_bytes());
    }

    /// A flattened object without file descriptors.
    pub fn write_flattened(&mut self, bytes: &[u8]) {
        self.write_i32(bytes.len() as i32);
        self.write_i32(0);
        self.write_bytes(bytes);
    }

    /// The parcel: the header, then the payload, then `objects`.
    pub fn finish(&self, objects: &[u8]) -> Vec<u8> {
        let payload_size = self.payload.len() as u32;
        let header = [
            payload_size,
            HEADER_SIZE as u32,
            objects.len() as u32,
            HEADER_SIZE as u32 + payload_size,
        ];
        let mut parcel: Vec<u8> = header
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        parcel.extend_from_slice(&self.payload);
        parcel.extend_from_slice(objects);
        parcel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes of a parcel that libnx writes for bqQuery(what = 2): the
    /// interface token, then the value (buffer_producer.c).
    fn query_parcel() -> Vec<u8> {
        let name = "android.gui.IGraphicBufferProducer";
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x100_i32.to_le_bytes());
        payload.extend_from_slice(&(name.len() as i32).to_le_bytes());
        for unit in name.encode_utf16().chain([0]) {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.resize(payload.len().next_multiple_of(4), 0);
        payload.extend_from_slice(&2_i32.to_le_bytes());
        let mut parcel = Vec::new();
        for value in [payload.len() as u32, 0x10, 0, 0x10 + payload.len() as u32] {
            parcel.extend_from_slice(&value.to_le_bytes());
        }
        parcel.extend_from_slice(&payload);
        parcel
    }

    #[test]
    fn reads_an_interface_token_and_values() {
        let parcel = query_parcel();
        let mut reader = ParcelReader::new(&parcel).unwrap();
        assert_eq!(
            reader.read_interface_token().unwrap(),
            "android.gui.IGraphicBufferProducer"
        );
        assert_eq!(reader.read_i32().unwrap(), 2);
        assert!(reader.read_i32().is_err());
    }

    #[test]
    fn rejects_a_payload_outside_the_parcel() {
        let mut parcel = query_parcel();
        parcel[0..4].copy_from_slice(&0x1000_u32.to_le_bytes());
        assert!(ParcelReader::new(&parcel).is_err());
        assert!(ParcelReader::new(&parcel[..8]).is_err());
    }

    #[test]
    fn flattened_objects_round_trip() {
        let mut writer = ParcelWriter::default();
        writer.write_i32(-11);
        writer.write_flattened(&[1, 2, 3, 4, 5]);
        writer.write_u32(7);
        let parcel = writer.finish(&[0; 4]);
        // The payload: 4 bytes, 8 bytes of object header, 5 bytes padded
        // to 8, and 4 bytes.
        assert_eq!(
            &parcel[..16],
            &[24, 0, 0, 0, 16, 0, 0, 0, 4, 0, 0, 0, 40, 0, 0, 0]
        );
        assert_eq!(parcel.len(), 16 + 24 + 4);
        let mut reader = ParcelReader::new(&parcel).unwrap();
        assert_eq!(reader.read_i32().unwrap(), -11);
        assert_eq!(reader.read_flattened().unwrap(), &[1, 2, 3, 4, 5]);
        assert_eq!(reader.read_u32().unwrap(), 7);
    }

    #[test]
    fn rejects_file_descriptors() {
        let mut writer = ParcelWriter::default();
        writer.write_i32(4);
        writer.write_i32(1);
        writer.write_i32(0);
        let parcel = writer.finish(&[]);
        assert!(
            ParcelReader::new(&parcel)
                .unwrap()
                .read_flattened()
                .is_err()
        );
    }
}

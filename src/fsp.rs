// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The file system service "fsp-srv" (nn::fssrv::sf::IFileSystemProxy),
//! and the storage interface that it gives (nn::fssrv::sf::IStorage).
//!
//! The command IDs come from the Switchbrew Filesystem_services page. A
//! process reads its RomFS (`crate::romfs`) through
//! OpenDataStorageByCurrentProcess, and opens its save data
//! (`crate::save_data`) through OpenSaveDataFileSystem.

use std::sync::Arc;

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::romfs::RomFs;
use crate::save_data::{ATTRIBUTE_SIZE, Attribute, Saves};
use crate::service::{Command, Context, Registry, Service};

/// File system Result codes (module 2) from Eden
/// src/core/file_sys/errors.h: InvalidOffset (6061) and InvalidSize
/// (6062).
pub const RESULT_INVALID_OFFSET: u32 = 6061 << 9 | 2;
pub const RESULT_INVALID_SIZE: u32 = 6062 << 9 | 2;

/// A session to fsp-srv.
pub struct FspSrv {
    /// The RomFS of the process, if the program has one.
    romfs: Option<Arc<RomFs>>,
    /// The save data of the process.
    saves: Arc<Saves>,
}

impl FspSrv {
    /// SetCurrentProcess: takes a u64 and the process ID of the client.
    /// The process ID names the client, and Smac runs one process, so the
    /// command only succeeds, as in Ryujinx (IFileSystemProxy.cs) and Eden
    /// (fsp_srv.cpp).
    fn set_current_process(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// OpenSaveDataFileSystem (51): takes the u8 SaveDataSpaceId, 7 bytes
    /// of padding and the 0x40-byte SaveDataAttribute (libnx
    /// fsOpenSaveDataFileSystem), and gives an IFileSystem of the save
    /// (crate::save_data).
    fn open_save_data_file_system(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some([space]), Some(attribute)) =
            (request.bytes::<1>(0), request.bytes::<ATTRIBUTE_SIZE>(8))
        else {
            return Err(Error::Unsupported(format!(
                "OpenSaveDataFileSystem with {} bytes of input, not 0x48",
                request.data.len()
            )));
        };
        match self.saves.open(space, &Attribute::parse(&attribute))? {
            Ok(file_system) => {
                context.output_object(Box::new(file_system));
                Ok(Reply::with_result(RESULT_SUCCESS))
            }
            Err(result) => Ok(Reply::with_result(result)),
        }
    }

    /// GetGlobalAccessLogMode (1005): the u32 AccessLogMode of the file
    /// system access log. Smac writes no access log: None (0), the value of
    /// Eden before a program sets another (fsp_srv.h, access_log_mode).
    fn get_global_access_log_mode(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: 0_u32.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// OpenDataStorageByCurrentProcess: gives an IStorage of the RomFS of
    /// the process. Eden gives ResultUnknown with a TODO for a process
    /// without a RomFS, so Smac stops with an error instead.
    fn open_data_storage_by_current_process(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let romfs = self.romfs.clone().ok_or_else(|| {
            Error::Unsupported(
                "OpenDataStorageByCurrentProcess for a program without a romfs folder".into(),
            )
        })?;
        context.output_object(Box::new(Storage { romfs }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for FspSrv {
    const NAME: &'static str = "fsp-srv";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "SetCurrentProcess",
            handler: FspSrv::set_current_process,
        },
        Command {
            id: 51,
            name: "OpenSaveDataFileSystem",
            handler: FspSrv::open_save_data_file_system,
        },
        Command {
            id: 200,
            name: "OpenDataStorageByCurrentProcess",
            handler: FspSrv::open_data_storage_by_current_process,
        },
        Command {
            id: 1005,
            name: "GetGlobalAccessLogMode",
            handler: FspSrv::get_global_access_log_mode,
        },
    ];
}

/// Adds fsp-srv to `registry`. Its sessions give `romfs` as the RomFS of
/// the process, and open the save data of `saves`.
pub fn register(registry: &mut Registry, romfs: Option<RomFs>, saves: Saves) {
    let romfs = romfs.map(Arc::new);
    let saves = Arc::new(saves);
    registry.register_with(move || FspSrv {
        romfs: romfs.clone(),
        saves: Arc::clone(&saves),
    });
}

/// An IStorage of a RomFS.
pub struct Storage {
    romfs: Arc<RomFs>,
}

impl Storage {
    /// Read: takes an i64 offset and an i64 size, and writes the bytes to
    /// the receive buffer. The checks are those of Eden (fs_i_storage.cpp,
    /// Read): a negative size is InvalidSize, then a negative offset is
    /// InvalidOffset. The size is at most the size of the buffer, as in
    /// Ryujinx (IStorage.cs, Read).
    fn read(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let (Some(offset), Some(size)) = (request.bytes::<8>(0), request.bytes::<8>(8)) else {
            return Err(Error::Unsupported(format!(
                "IStorage Read with {} bytes of input, not 16",
                request.data.len()
            )));
        };
        let (offset, size) = (i64::from_le_bytes(offset), i64::from_le_bytes(size));
        if size < 0 {
            return Ok(Reply::with_result(RESULT_INVALID_SIZE));
        }
        if offset < 0 {
            return Ok(Reply::with_result(RESULT_INVALID_OFFSET));
        }
        let buffer = request
            .receives
            .first()
            .ok_or_else(|| Error::Unsupported("IStorage Read without a receive buffer".into()))?;
        let size = (size as u64).min(buffer.size);
        let offset = offset as u64;
        if offset.saturating_add(size) > self.romfs.size() {
            return Err(Error::Unsupported(format!(
                "IStorage Read of {size:#x} bytes at {offset:#x}, past the end of the \
                 {:#x}-byte RomFS",
                self.romfs.size()
            )));
        }
        let mut bytes = vec![0; size as usize];
        self.romfs
            .read(offset, &mut bytes)
            .map_err(|error| Error::Unsupported(format!("cannot read the RomFS: {error}")))?;
        context.write(buffer.address, &bytes)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetSize: gives the size of the storage as a u64.
    fn get_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: self.romfs.size().to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

impl Service for Storage {
    const NAME: &'static str = "IStorage";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Read",
            handler: Storage::read,
        },
        Command {
            id: 4,
            name: "GetSize",
            handler: Storage::get_size,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::romfs::tests::TestFolder;
    use crate::service::Session;

    /// A context that records the output objects and the memory writes.
    #[derive(Default)]
    struct Recorder {
        objects: Vec<Box<dyn Session>>,
        writes: Vec<(u64, Vec<u8>)>,
    }

    impl Context for Recorder {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            Ok(None)
        }

        fn output_object(&mut self, object: Box<dyn Session>) {
            self.objects.push(object);
        }

        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            self.writes.push((address, bytes.to_vec()));
            Ok(())
        }

        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), Error> {
            unreachable!("fsp-srv reads no memory")
        }

        fn uptime(&self) -> std::time::Duration {
            unreachable!("fsp-srv reads no clock")
        }

        fn create_event(&mut self) -> crate::event::EventId {
            unreachable!("the service of the test has no events")
        }

        fn event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no events")
        }

        fn writable_event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no writable events")
        }

        fn transfer_memory(&self, _: u32) -> Option<(u64, u64)> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn write_mapped(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn keep_transfer_memory(&mut self, _: u32) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn signal_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn clear_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn shared_memory(
            &mut self,
            _: &'static str,
            _: u64,
            _: crate::memory_map::Permission,
            _: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            unreachable!("fsp-srv has no shared memory")
        }

        fn debug_text(&mut self, _: String) {
            unreachable!("the service of the test writes no debug text")
        }

        fn warn(&mut self, _: String) {
            unreachable!("the service of the test writes no warning")
        }

        fn open_session(&mut self, _: Box<dyn Session>) -> Result<u32, Error> {
            unreachable!("the service of the test opens no session")
        }
    }

    /// Saves without a data folder or a program ID.
    fn no_saves() -> Arc<Saves> {
        Arc::new(Saves::new(Err("no data folder".into()), None))
    }

    fn storage() -> (TestFolder, Storage) {
        let folder = TestFolder::new();
        folder.write("hello.txt", b"Hello, storage.");
        let romfs = Arc::new(RomFs::build(&folder.0).unwrap());
        (folder, Storage { romfs })
    }

    /// A Read request for `size` bytes at `offset`, into a buffer of
    /// `buffer` bytes at 0x1000.
    fn read(offset: i64, size: i64, buffer: u64) -> Request {
        let mut data = offset.to_le_bytes().to_vec();
        data.extend_from_slice(&size.to_le_bytes());
        Request {
            message_type: 4,
            command: 0,
            data,
            receives: vec![Buffer {
                address: 0x1000,
                size: buffer,
            }],
            ..Request::default()
        }
    }

    #[test]
    fn the_global_access_log_mode_is_none() {
        let mut fsp = FspSrv {
            romfs: None,
            saves: no_saves(),
        };
        let request = Request {
            message_type: 4,
            command: 1005,
            ..Request::default()
        };
        let reply = Session::invoke(&mut fsp, &mut Recorder::default(), &request).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, 0_u32.to_le_bytes());
    }

    #[test]
    fn read_writes_the_bytes_of_the_romfs_to_the_buffer() {
        let (_folder, mut storage) = storage();
        let mut context = Recorder::default();
        let reply = storage.read(&mut context, &read(0x200, 15, 0x100)).unwrap();
        assert_eq!(reply.result, 0);
        assert_eq!(context.writes, [(0x1000, b"Hello, storage.".to_vec())]);
        // At most the size of the buffer.
        storage.read(&mut context, &read(0x200, 15, 5)).unwrap();
        assert_eq!(context.writes[1], (0x1000, b"Hello".to_vec()));
    }

    #[test]
    fn get_size_gives_the_size_of_the_romfs() {
        let (_folder, mut storage) = storage();
        let reply = storage
            .get_size(&mut Recorder::default(), &Request::default())
            .unwrap();
        assert_eq!(reply.data, storage.romfs.size().to_le_bytes());
    }

    #[test]
    fn read_errors() {
        let (_folder, mut storage) = storage();
        let mut context = Recorder::default();
        let mut result = |request| storage.read(&mut context, &request);
        assert_eq!(result(read(0, -1, 0x10)).unwrap().result, 0x2f5c02);
        assert_eq!(result(read(-1, 1, 0x10)).unwrap().result, 0x2f5a02);
        // InvalidSize comes first.
        assert_eq!(result(read(-1, -1, 0x10)).unwrap().result, 0x2f5c02);
        let error = result(read(0x1000, 0x10, 0x10)).unwrap_err();
        assert!(error.to_string().contains("past the end"), "{error}");
        let no_buffer = Request {
            receives: vec![],
            ..read(0, 1, 0)
        };
        assert_eq!(
            result(no_buffer).unwrap_err().to_string(),
            "unsupported: IStorage Read without a receive buffer"
        );
        let short = Request {
            data: vec![0; 8],
            ..read(0, 1, 0x10)
        };
        assert_eq!(
            result(short).unwrap_err().to_string(),
            "unsupported: IStorage Read with 8 bytes of input, not 16"
        );
        assert!(context.writes.is_empty());
    }

    #[test]
    fn open_data_storage_gives_a_storage_object() {
        let (_folder, storage) = storage();
        let mut fsp = FspSrv {
            romfs: Some(storage.romfs),
            saves: no_saves(),
        };
        let mut context = Recorder::default();
        fsp.open_data_storage_by_current_process(&mut context, &Request::default())
            .unwrap();
        assert_eq!(context.objects.len(), 1);
        assert_eq!(context.objects[0].service_name(), "IStorage");
        let mut without = FspSrv {
            romfs: None,
            saves: no_saves(),
        };
        let error = without
            .open_data_storage_by_current_process(&mut context, &Request::default())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: OpenDataStorageByCurrentProcess for a program without a romfs folder"
        );
    }

    /// OpenSaveDataFileSystem takes the space ID in the first byte and the
    /// attribute at 8 (libnx fsOpenSaveDataFileSystem), and gives an
    /// IFileSystem, or TargetNotFound for a missing save of another
    /// program.
    #[test]
    fn open_save_data_file_system_gives_a_file_system() {
        let folder = std::env::temp_dir().join(format!("smac-fsp-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let mut fsp = FspSrv {
            romfs: None,
            saves: Arc::new(Saves::new(Ok(folder.clone()), Some(0x0100_0000_0000_1000))),
        };
        // Space 1 (User), then the Device save data (type 3) of the program.
        let mut data = vec![1, 0, 0, 0, 0, 0, 0, 0];
        data.extend_from_slice(&[0; ATTRIBUTE_SIZE]);
        data[8 + 0x20] = 3;
        let mut request = Request {
            message_type: 4,
            command: 51,
            data,
            ..Request::default()
        };
        let mut context = Recorder::default();
        let reply = Session::invoke(&mut fsp, &mut context, &request).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(context.objects.len(), 1);
        assert_eq!(context.objects[0].service_name(), "IFileSystem");
        assert!(folder.join("save/0100000000001000/device").is_dir());
        // The save of another program.
        request.data[8] = 0x20;
        let reply = Session::invoke(&mut fsp, &mut context, &request).unwrap();
        assert_eq!(reply.result, 0x7d402);
        assert_eq!(context.objects.len(), 1);
        request.data.truncate(0x47);
        let error = Session::invoke(&mut fsp, &mut context, &request).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: OpenSaveDataFileSystem with 71 bytes of input, not 0x48"
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! pl:u, the shared font service: it gives the shared memory of the
//! shared fonts (`crate::shared_font`), and the offset and size of each
//! font in it. The commands are those that libnx pl.c sends
//! (plInitialize and plGetSharedFontByType), with the IDs of libnx and
//! the Switchbrew PL services page.

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::memory_map::Permission;
use crate::service::{Command, Context, Service};
use crate::shared_font::{self, Region};

/// The load state of a font that is loaded: libnx _plRequestLoadWait
/// waits for 1.
const LOADED: u32 = 1;

/// A session to pl:u.
#[derive(Default)]
pub struct PlatformServiceManager;

impl PlatformServiceManager {
    /// RequestLoad: takes a font type. The fonts are loaded already, so it
    /// only succeeds, as in Eden (ns/platform_service_manager.cpp).
    fn request_load(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        font_type("RequestLoad", request)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetLoadState: takes a font type, and gives Loaded.
    fn load_state(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        font_type("GetLoadState", request)?;
        Ok(u32_reply(LOADED))
    }

    /// GetSize: takes a font type, and gives the size of its font.
    fn size(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        Ok(u32_reply(region(font_type("GetSize", request)?).size))
    }

    /// GetSharedMemoryAddressOffset: takes a font type, and gives the
    /// offset of its font in the shared memory.
    fn offset(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let font = font_type("GetSharedMemoryAddressOffset", request)?;
        Ok(u32_reply(region(font).offset))
    }

    /// GetSharedMemoryNativeHandle: a copy handle to the shared memory of
    /// the fonts, which libnx maps read-only.
    fn shared_memory(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let handle = context.shared_memory(
            "pl:u",
            shared_font::SHARED_MEMORY_SIZE,
            Permission::READ,
            &shared_font::shared_memory,
        )?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }
}

impl Service for PlatformServiceManager {
    const NAME: &'static str = "pl:u";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "RequestLoad",
            handler: PlatformServiceManager::request_load,
        },
        Command {
            id: 1,
            name: "GetLoadState",
            handler: PlatformServiceManager::load_state,
        },
        Command {
            id: 2,
            name: "GetSize",
            handler: PlatformServiceManager::size,
        },
        Command {
            id: 3,
            name: "GetSharedMemoryAddressOffset",
            handler: PlatformServiceManager::offset,
        },
        Command {
            id: 4,
            name: "GetSharedMemoryNativeHandle",
            handler: PlatformServiceManager::shared_memory,
        },
    ];
}

/// The u32 font type at the start of the input of `command`.
fn font_type(command: &str, request: &Request) -> Result<u32, Error> {
    request
        .bytes::<4>(0)
        .map(u32::from_le_bytes)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "pl:u {command} with {} bytes of input",
                request.data.len()
            ))
        })
}

/// The region of the font of `font_type`. A type past the six types has
/// an empty region at 0, as in Eden (GetSharedFontRegion).
fn region(font_type: u32) -> Region {
    let regions = shared_font::regions();
    regions
        .get(font_type as usize)
        .copied()
        .unwrap_or(Region { offset: 0, size: 0 })
}

fn u32_reply(value: u32) -> Reply {
    Reply {
        data: value.to_le_bytes().to_vec(),
        ..Reply::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;

    fn request(command: u32, data: &[u8]) -> Request {
        Request {
            message_type: 4,
            command,
            data: data.to_vec(),
            ..Request::default()
        }
    }

    /// A client that gives each shared memory request the handle 0x55,
    /// and keeps the contents.
    #[derive(Default)]
    struct Client {
        shared: Option<(&'static str, u64, Permission, Vec<u8>)>,
    }

    impl Context for Client {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            unreachable!()
        }

        fn output_object(&mut self, _: Box<dyn Session>) {
            unreachable!()
        }

        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!()
        }

        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), Error> {
            unreachable!()
        }

        fn uptime(&self) -> std::time::Duration {
            unreachable!()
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
            name: &'static str,
            size: u64,
            permission: Permission,
            contents: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            self.shared = Some((name, size, permission, contents()));
            Ok(0x55)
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

    fn u32_of(reply: &Reply) -> u32 {
        u32::from_le_bytes(reply.data[..4].try_into().unwrap())
    }

    #[test]
    fn each_font_type_has_its_region_and_is_loaded() {
        let mut service = PlatformServiceManager;
        let mut client = Client::default();
        for (font, region) in shared_font::regions().iter().enumerate() {
            let input = (font as u32).to_le_bytes();
            let reply = service.invoke(&mut client, &request(0, &input)).unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            let reply = service.invoke(&mut client, &request(1, &input)).unwrap();
            assert_eq!(u32_of(&reply), 1);
            let reply = service.invoke(&mut client, &request(2, &input)).unwrap();
            assert_eq!(u32_of(&reply), region.size);
            let reply = service.invoke(&mut client, &request(3, &input)).unwrap();
            assert_eq!(u32_of(&reply), region.offset);
        }
        // Type 6 has an empty region.
        let reply = service
            .invoke(&mut client, &request(2, &6_u32.to_le_bytes()))
            .unwrap();
        assert_eq!(u32_of(&reply), 0);
        let error = service.invoke(&mut client, &request(2, &[])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: pl:u GetSize with 0 bytes of input"
        );
    }

    #[test]
    fn the_shared_memory_holds_the_fonts() {
        let mut service = PlatformServiceManager;
        let mut client = Client::default();
        let reply = service.invoke(&mut client, &request(4, &[])).unwrap();
        assert_eq!(reply.copy_handles, [0x55]);
        let (name, size, permission, contents) = client.shared.unwrap();
        assert_eq!(
            (name, size, permission),
            ("pl:u", 0x110_0000, Permission::READ)
        );
        assert_eq!(contents, shared_font::shared_memory());
    }
}

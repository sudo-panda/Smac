// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Test homebrew that the tests build from source with devkitA64 and libnx
//! (`tests/homebrew/`). The tests have `needs_devkitpro` in their names.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

mod needs_devkitpro {
    use smac::nro::Nro;

    use super::common::homebrew;

    #[test]
    fn hello_builds_into_an_nro_that_smac_parses() {
        let bytes = homebrew::nro("hello");
        let nro = Nro::parse(&bytes).unwrap();
        assert_eq!(nro.text.offset, 0);
        assert_ne!(nro.data.size, 0);
    }

    mod needs_vm {
        use smac::hv::Error;
        use smac::layout::CODE_START;
        use smac::nro::Nro;

        use super::super::common::{homebrew, run_nro};

        /// libnx starts the NRO (crt0, then __nx_dynamic: it clears the
        /// BSS and applies the relocations). Then __nx_dynamic calls
        /// svcSetMemoryPermission (svc 0x2 in libnx svc.s) with Perm_R (1)
        /// to make the relro area at the start of the data segment
        /// read-only. The kernel does not implement it yet.
        #[test]
        fn hello_starts_and_stops_at_the_first_unimplemented_svc() {
            let bytes = homebrew::nro("hello");
            let nro = Nro::parse(&bytes).unwrap();
            let run = run_nro(&bytes).unwrap();
            let error = run.result.unwrap_err();
            assert_eq!(error, Error::UnimplementedSvc { number: 0x02 });
            assert_eq!(error.to_string(), "unimplemented SVC 0x02");
            let [call] = run.svc_history[..] else {
                panic!("unexpected SVCs: {:x?}", run.svc_history);
            };
            assert_eq!(call.number, 0x02);
            assert_eq!(call.args[0], CODE_START + nro.data.offset);
            let size = call.args[1];
            assert!(size != 0 && size <= nro.data.size && size.is_multiple_of(0x1000));
            assert_eq!(call.args[2], 1);
        }
    }
}

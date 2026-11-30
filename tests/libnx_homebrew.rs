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

        /// The HLE loop: hello runs until the first SVC that the kernel
        /// does not implement.
        ///
        /// libnx starts the NRO: crt0, then __nx_dynamic clears the BSS and
        /// applies the relocations. Then __nx_dynamic makes the relro area
        /// at the start of the data segment read-only with
        /// svcSetMemoryPermission (svc 0x2 in libnx svc.s, Perm_R = 1), and
        /// locks its permission with svcSetMemoryAttribute (svc 0x3,
        /// MemAttr_IsPermissionLocked = 0x10 as the mask and the value).
        /// Then virtmemSetup asks svcGetInfo (svc 0x29) for
        /// InfoType_AliasRegionAddress (2) of CUR_PROCESS_HANDLE
        /// (0xffff8001).
        #[test]
        fn hello_runs_until_the_first_unimplemented_svc() {
            let bytes = homebrew::nro("hello");
            let nro = Nro::parse(&bytes).unwrap();
            let run = run_nro(&bytes).unwrap();
            let error = run.result.unwrap_err();
            assert_eq!(error, Error::UnimplementedSvc { number: 0x29 });
            assert_eq!(error.to_string(), "unimplemented SVC 0x29");
            let numbers: Vec<u16> = run.svc_history.iter().map(|call| call.number).collect();
            assert_eq!(numbers, [0x02, 0x03, 0x29]);
            let relro = CODE_START + nro.data.offset;
            let [permission, attribute, info] = &run.svc_history[..] else {
                unreachable!();
            };
            assert_eq!(info.args[1..4], [2, 0xffff_8001, 0]);
            let size = permission.args[1];
            assert!(size != 0 && size <= nro.data.size && size.is_multiple_of(0x1000));
            assert_eq!(permission.args[..3], [relro, size, 1]);
            // svcSetMemoryPermission returned ResultSuccess in X0.
            assert_eq!(attribute.args[..4], [relro, size, 0x10, 0x10]);
        }
    }
}

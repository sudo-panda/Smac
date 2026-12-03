// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Test homebrew that the tests build from source with devkitA64 and libnx
//! (`tests/homebrew/`). The tests have `needs_devkitpro` in their names.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

mod needs_devkitpro {
    use smac::console::Console;
    use smac::mmu::Access;
    use smac::nro::Nro;

    use super::common::homebrew;

    #[test]
    fn hello_builds_into_an_nro_that_smac_parses() {
        let bytes = homebrew::nro("hello");
        let nro = Nro::parse(&bytes).unwrap();
        assert_eq!(nro.text.offset, 0);
        assert_ne!(nro.data.size, 0);
    }

    #[test]
    fn service_builds_into_an_nro_that_smac_parses() {
        Nro::parse(&homebrew::nro("service")).unwrap();
    }

    #[test]
    fn sync_builds_into_an_nro_that_smac_parses() {
        Nro::parse(&homebrew::nro("sync")).unwrap();
    }

    #[test]
    fn threads_builds_into_an_nro_that_smac_parses() {
        Nro::parse(&homebrew::nro("threads")).unwrap();
    }

    /// elf2nso compresses each segment with LZ4, and npdmtool makes the
    /// NPDM of npdm.json: a Switch 1 program with priority 44 on core 0
    /// and a 1 MiB stack.
    #[test]
    fn read_romfs_builds_into_an_exefs_that_smac_loads() {
        let path = homebrew::exefs("read_romfs");
        let program = smac::program::load(&path).unwrap();
        let settings = program.image.settings;
        assert_eq!(settings.console, Console::Switch1);
        assert_eq!(
            (settings.main_thread_priority, settings.main_thread_core),
            (44, 0)
        );
        assert_eq!(
            program.image.entry.sp,
            smac::layout::STACK_REGION.start + 0x10_0000
        );
        // The text of rtld and of main.
        let texts = program
            .image
            .mappings
            .iter()
            .filter(|mapping| mapping.access == Access::UserReadExecute)
            .count();
        assert_eq!(texts, 2);
        assert!(path.join("romfs/folder/nested.txt").is_file());
        // Flags bits 0 to 2: each segment is compressed (Switchbrew NSO
        // page).
        for module in ["rtld", "main"] {
            let bytes = std::fs::read(path.join("exefs").join(module)).unwrap();
            assert_eq!(bytes[0xc] & 0b111, 0b111, "{module}");
        }
    }

    mod needs_vm {
        use std::fs;
        use std::path::Path;

        use smac::console::Console;
        use smac::hv::Error;
        use smac::kernel::Trace;
        use smac::layout::{CODE_START, STACK_REGION};
        use smac::loader::STACK_SIZE;
        use smac::nro::Nro;

        use super::super::common::nup::{
            BASE, TestFile, TestPackage, UPDATE, nup, raw_block_frame,
        };
        use smac::keyboard::KeyEvent;

        use super::super::common::{
            DEADLINE, TEST_SHARED_MEMORY_TEXT, homebrew, run_nro, run_nro_feeding,
            run_nro_with_frames, run_nro_with_gamepad, run_nro_with_keys, run_nro_with_setup,
            run_program,
        };

        /// The HLE loop: hello runs until the first SVC that the kernel
        /// does not implement. The SVC numbers are from libnx svc.s, and
        /// the order from libnx v4.12.0:
        ///
        /// 1. crt0, then __nx_dynamic: it clears the BSS, applies the
        ///    relocations, makes the relro area at the start of the data
        ///    segment read-only with svcSetMemoryPermission (0x02,
        ///    Perm_R = 1), and locks its permission with
        ///    svcSetMemoryAttribute (0x03, MemAttr_IsPermissionLocked =
        ///    0x10).
        /// 2. virtmemSetup asks svcGetInfo (0x29) for the regions of
        ///    CUR_PROCESS_HANDLE (0xffff8001): the alias region (2, 3) and
        ///    its extra size (28), the heap region (4, 5), the ASLR region
        ///    (12, 13) and the stack region (14, 15).
        /// 3. __libnx_init_thread asks svcQueryMemory (0x06) for the
        ///    memory of the stack.
        /// 4. __appInit calls smInitialize, which connects to the "sm:"
        ///    port with svcConnectToNamedPort (0x1f), and sends requests
        ///    with svcSendSyncRequest (0x21) on the session handle:
        ///    QueryPointerBufferSize (in serviceCreate), then
        ///    RegisterClient.
        /// 5. The loader config gives the Horizon version (20.0.0), so
        ///    __appInit does not ask set:sys for it. appletInitialize asks
        ///    sm: for "apm" with GetServiceHandle. Smac has no apm service.
        #[test]
        fn hello_runs_until_the_first_unimplemented_svc() {
            let bytes = homebrew::nro("hello");
            let nro = Nro::parse(&bytes).unwrap();
            let run = run_nro(&bytes).unwrap();
            let error = run.result.unwrap_err();
            assert_eq!(error, Error::Unimplemented("service apm".into()));
            assert_eq!(error.to_string(), "unimplemented service apm");
            let numbers: Vec<u16> = run.svc_history.iter().map(|call| call.number).collect();
            let mut expected = vec![0x02, 0x03];
            expected.extend([0x29; 9]);
            expected.extend([0x06, 0x1f, 0x21, 0x21, 0x21]);
            assert_eq!(numbers, expected);
            let history = &run.svc_history;
            let relro = CODE_START + nro.data.offset;
            let size = history[0].args[1];
            assert!(size != 0 && size <= nro.data.size && size.is_multiple_of(0x1000));
            assert_eq!(history[0].args[..3], [relro, size, 1]);
            assert_eq!(history[1].args[..4], [relro, size, 0x10, 0x10]);
            let info_types: Vec<u64> = history[2..11].iter().map(|call| call.args[1]).collect();
            assert_eq!(info_types, [2, 3, 28, 4, 5, 12, 13, 14, 15]);
            for call in &history[2..11] {
                assert_eq!(call.args[2..4], [0xffff_8001, 0]);
            }
            // svcQueryMemory for an address on the stack.
            let stack = STACK_REGION.start..STACK_REGION.start + STACK_SIZE;
            assert!(stack.contains(&history[11].args[2]));
            // The requests go to the sm: session: handle 2, the first
            // handle after the main thread.
            for call in &history[13..16] {
                assert_eq!(call.args[0], 2);
            }
        }

        /// The milestone 6 test: the program gets a session to the test
        /// service "smac:t" from sm:, sends command 0, and then command 1,
        /// which the service does not have.
        #[test]
        fn service_gets_a_session_from_sm_and_sends_a_command() {
            let run = run_nro(&homebrew::nro("service")).unwrap();
            assert_eq!(run.debug_output, ["command 0: result 0x0, output 42"]);
            let error = run.result.unwrap_err();
            assert_eq!(
                error,
                Error::UnimplementedCommand {
                    service: "smac:t",
                    command: 1
                }
            );
            assert_eq!(error.to_string(), "unimplemented smac:t command 1");
        }

        /// The milestone 7 test: the program starts two threads with libnx
        /// threadCreate, on cores 0 and 1. Each thread marks that it runs,
        /// then spins until it sees the other thread run, for at most one
        /// second of the system counter.
        /// Neither thread lets another thread run on its core, so both see
        /// the other one only if the two cores run them at the same time.
        #[test]
        fn threads_run_at_the_same_time_on_two_cores() {
            let run = run_nro(&homebrew::nro("threads")).unwrap();
            assert_eq!(run.debug_output, ["saw the other thread: 1 1"]);
            run.result.unwrap();
            // svcCreateThread (0x08): W4 is the priority and W5 the core.
            let creates: Vec<[u64; 2]> = run
                .svc_history
                .iter()
                .filter(|call| call.number == 0x08)
                .map(|call| [call.args[4], call.args[5]])
                .collect();
            assert_eq!(creates, [[0x2c, 0], [0x2c, 1]]);
        }

        /// Four threads on four cores add to a counter with a libnx lock,
        /// three threads wait for a condition variable that the main thread
        /// signals, and a wait with a timeout gives TimedOut and holds the
        /// lock again. Then four threads wait for a lock, and take it in the
        /// order of their priorities. libnx calls svcArbitrateLock and svcArbitrateUnlock
        /// when threads wait for a lock, and svcWaitProcessWideKeyAtomic and
        /// svcSignalProcessWideKey for condition variables.
        #[test]
        fn locks_and_condition_variables_work_across_cores() {
            let run = run_nro(&homebrew::nro("sync")).unwrap();
            assert_eq!(
                run.debug_output,
                [
                    "count 80000, woken 3, timeout 0xea01, held 1",
                    "order 3 2 1 0, waiting 1, final 0",
                ]
            );
            run.result.unwrap();
            // The timed wait is among the last SVCs.
            assert!(run.svc_history.iter().any(|call| call.number == 0x1c));
        }

        /// The milestone 8 test: the test ExeFS read_romfs loads, starts at
        /// rtld, reaches main, and reads two files of its romfs folder.
        ///
        /// 1. The test rtld queries the memory from CODE_START with
        ///    svcQueryMemory (0x06), finds main and jumps to it.
        /// 2. libnx starts as an NSO: after __nx_dynamic and virtmemSetup
        ///    (see hello), __libnx_initheap asks svcGetInfo (0x29) for
        ///    TotalMemorySize (6) and UsedMemorySize (7), and makes a heap
        ///    of the total minus the used memory minus 2 MiB, rounded down
        ///    to 2 MiB, with svcSetHeapSize (0x01).
        /// 3. fsInitialize gets fsp-srv from sm:, makes the session a
        ///    domain (control command 0), sends SetCurrentProcess, and
        ///    clones the session twice for its session manager (control
        ///    command 2; libnx __nx_fs_num_sessions is 3).
        /// 4. romfsInit gets an IStorage object of the domain with
        ///    OpenDataStorageByCurrentProcess, and reads the RomFS header
        ///    and tables with IStorage Read into receive buffers.
        /// 5. main reads the two files, and prints them.
        #[test]
        fn read_romfs_reads_two_files_of_its_romfs() {
            let program = smac::program::load(&homebrew::exefs("read_romfs")).unwrap();
            let trace = Trace {
                svc: true,
                ipc: true,
            };
            let (run, lines) = run_program(&program, trace, DEADLINE).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "main started",
                    "Hello from the RomFS of a test ExeFS.\n",
                    "A file in a folder of the RomFS.\n"
                ]
            );
            // The SVC trace has every SVC, from the first: "svc 0x06
            // QueryMemory x0=.. x1=.. x2=.. x3=..".
            let svcs: Vec<&String> = lines
                .iter()
                .filter(|line| line.starts_with("svc "))
                .collect();
            let argument = |line: &str, name: &str| {
                let value = line
                    .split(' ')
                    .find_map(|part| part.strip_prefix(name))
                    .unwrap();
                u64::from_str_radix(value.trim_start_matches("0x"), 16).unwrap()
            };
            assert!(svcs[0].starts_with("svc 0x06 QueryMemory"), "{}", svcs[0]);
            assert_eq!(argument(svcs[0], "x2="), CODE_START);
            let set_heap_size = svcs
                .iter()
                .find(|line| line.starts_with("svc 0x01 SetHeapSize"))
                .expect("svcSetHeapSize");
            let heap_size = argument(set_heap_size, "x1=");
            let total = Console::Switch1.total_memory();
            assert!(
                heap_size < total && heap_size > total - (64 << 20),
                "{heap_size:#x}"
            );
            assert_eq!(heap_size % (2 << 20), 0);
            let count = |line: &str| lines.iter().filter(|other| *other == line).count();
            assert_eq!(count("ipc fsp-srv control command 0"), 1);
            assert_eq!(count("ipc fsp-srv SetCurrentProcess (1)"), 1);
            assert_eq!(count("ipc fsp-srv control command 2"), 2);
            assert_eq!(
                count("ipc fsp-srv OpenDataStorageByCurrentProcess (200)"),
                1
            );
            assert!(count("ipc IStorage Read (0)") >= 2, "{lines:#?}");
        }

        /// shared_memory gets a copy handle to the shared memory of smac:t
        /// (command 2), maps it with shmemMap (svcMapSharedMemory, 0x13, at
        /// an address from virtmemFindAslr) and prints its text. Then the
        /// Result codes, as Eden gives them (svc/svc_shared_memory.cpp,
        /// k_shared_memory.cpp and k_page_table_base.cpp):
        ///
        /// 1. the pages are mapped: InvalidCurrentMemory (0xd401);
        /// 2. half the size: InvalidSize (0xca01);
        /// 3. read and write: InvalidNewMemoryPermission (0xd801);
        /// 4. in the heap region: InvalidMemoryRegion (0xdc01);
        /// 5. at the kernel code page, below the ASLR region:
        ///    InvalidMemoryRegion;
        /// 6. no handle: InvalidHandle (0xe401);
        /// 7. shmemUnmap (svcUnmapSharedMemory, 0x14): success;
        /// 8. again, where no pages are mapped: InvalidCurrentMemory;
        /// 9. svcCloseHandle: success.
        #[test]
        fn shared_memory_maps_the_shared_memory_of_a_service() {
            let run = run_nro(&homebrew::nro("shared_memory")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    TEST_SHARED_MEMORY_TEXT,
                    "results: 0xd401 0xca01 0xd801 0xdc01 0xdc01 0xe401 0x0 0xd401 0x0"
                ]
            );
        }

        /// The milestone 9 time test. timeInitialize (libnx time.c) gets
        /// the clocks and ITimeZoneService from time:u (commands 0 to 4)
        /// and maps the shared memory of the clocks (command 20). Then:
        ///
        /// 1. timeGetCurrentTime reads the user clock from the shared
        ///    memory: the UTC time of the host.
        /// 2. LoadTimeZoneRule (4) and ToCalendarTime (100) convert
        ///    2024-07-01T12:00:00Z to America/New_York: 08:00 EDT, the
        ///    answer of `TZ=America/New_York date -r 1719835200` on macOS.
        /// 3. GetDeviceLocationName (0) gives "UTC", and
        ///    ToCalendarTimeWithMyRule (101) converts to UTC.
        /// 4. A location name with no zone gives TimeZoneNotFound
        ///    (0x7ba74: module 116, description 989).
        #[test]
        fn time_converts_a_fixed_utc_time_to_a_time_zone() {
            let before = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let run = run_nro(&homebrew::nro("time")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            let lines = &run.debug_output;
            assert_eq!(lines.len(), 5, "{lines:#?}");
            let now: u64 = lines[0]
                .strip_prefix("now: result 0x0, ")
                .unwrap_or_else(|| panic!("{}", lines[0]))
                .parse()
                .unwrap();
            assert!(
                now >= before.saturating_sub(1) && now <= before + 5,
                "{now} {before}"
            );
            assert_eq!(
                lines[1..],
                [
                    "2024-07-01 08:00:00 EDT -14400 wday=1 yday=182 dst=1",
                    "device: result 0x0, UTC",
                    "2024-07-01 12:00:00 UTC 0 wday=1 yday=182 dst=0",
                    "Nowhere/Town: result 0x7ba74",
                ]
            );
        }

        /// The milestone 9 font test. plInitialize (libnx pl.c) maps the
        /// shared memory of pl:u (command 4), and plGetSharedFontByType
        /// asks for the load state, size and offset of each font (commands
        /// 1 to 3, and 0 once if a font were not loaded). Each font follows
        /// its header, which starts with 0x18029a7f in little-endian order.
        /// Then stb_truetype draws HIRAGANA LETTER A of BIZ UDGothic.
        #[test]
        fn font_draws_a_glyph_of_the_shared_font() {
            let run = run_nro(&homebrew::nro("font")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            let lines = &run.debug_output;
            for (font, region) in smac::shared_font::regions().iter().enumerate() {
                let expected = format!(
                    "font {font}: result 0x0, offset {:#x}, size {:#x}, header 7f9a0218",
                    region.offset, region.size
                );
                assert_eq!(lines[font], expected);
            }
            let glyph: Vec<&str> = lines[6..].iter().map(String::as_str).collect();
            assert_eq!(glyph, GLYPH);
        }

        /// HIRAGANA LETTER A of BIZ UDGothic at 16 pixels, from stb_truetype:
        /// its size, then its rows.
        const GLYPH: [&str; 16] = [
            "glyph U+3042: 14x15",
            "..............",
            ".....#........",
            ".....#........",
            ".############.",
            ".....#........",
            ".....#........",
            "....#######...",
            "...###...###..",
            "..#..#..#...#.",
            ".#...#.##...#.",
            ".#...###....##",
            "##...##.....#.",
            ".#.###.....##.",
            ".###....####..",
            "........#.....",
        ];

        /// firmware gets the firmware version from set:sys with
        /// GetFirmwareVersion2 (4, which libnx setsysGetFirmwareVersion sends
        /// on 3.0.0+) and GetFirmwareVersion (3). Both write the version
        /// that Smac makes (smac::set_sys::firmware_version) to the pointer
        /// buffer.
        #[test]
        fn firmware_gets_the_firmware_version() {
            let run = run_nro(&homebrew::nro("firmware")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            let fields = "result 0x0, 20.0.0 rev 0.0, NX, hash \"\", 20.0.0, \
                          NintendoSDK Firmware for NX 20.0.0-0.0";
            assert_eq!(
                run.debug_output,
                [
                    format!("GetFirmwareVersion2: {fields}"),
                    format!("GetFirmwareVersion: {fields}"),
                ]
            );
        }

        /// pad gets the shared memory of hid (hidInitialize: CreateAppletResource
        /// and GetSharedMemoryHandle), activates the npads and sets the
        /// supported styles and players (padConfigureInput:
        /// ActivateNpadWithRevision 109, SetSupportedNpadIdType 102 and
        /// SetSupportedNpadStyleSet 100). Within one second the update task
        /// writes the Pro Controller of player 1: style FullKey (1), device
        /// type FullKey (1), and no buttons.
        #[test]
        fn pad_finds_a_connected_pro_controller() {
            let run = run_nro(&homebrew::nro("pad")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                ["connected: style 0x1, device type 0x1, buttons 0x0, left stick 0 0"]
            );
        }

        /// keyboard activates the keyboard (ActivateKeyboard 31) and reads
        /// its LIFO: the update writes new entries, with no modifiers and
        /// no keys.
        #[test]
        fn keyboard_gets_entries_with_no_keys() {
            let run = run_nro(&homebrew::nro("keyboard")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(run.debug_output, ["updated: modifiers 0x0, keys 0x0"]);
        }

        /// players finds the controllers of five players in handheld mode, as
        /// Ryujinx connects them (NpadDevices.cs, SetupNpad): player 1 has a
        /// handheld controller, which is the Handheld npad, so player 1 has
        /// none; players 2 to 5 have a Joy-Con pair (style JoyDual 0x4, both
        /// Joy-Con 0x30), a left Joy-Con (JoyLeft 0x8, 0x10), a right Joy-Con
        /// (JoyRight 0x10, 0x20) and a Pro Controller (FullKey 0x1, 0x1).
        /// The footers are those of handheld mode (libnx
        /// HidAppletFooterUiType). The buttons of player n are bit n - 1, and
        /// each reaches its npad.
        #[test]
        fn players_have_their_controller_types() {
            use smac::hid::{ControllerType, PadState};
            let run = run_nro_with_setup(&homebrew::nro("players"), |kernel| {
                let input = kernel.hid_input();
                input.set_docked(false);
                let types = [
                    ControllerType::Handheld,
                    ControllerType::JoyConPair,
                    ControllerType::JoyConLeft,
                    ControllerType::JoyConRight,
                    ControllerType::ProController,
                ];
                for (player, controller) in types.into_iter().enumerate() {
                    input.connect(player, Some(controller)).unwrap();
                    let state = PadState {
                        buttons: 1 << player,
                        ..PadState::default()
                    };
                    input.set(player, state);
                }
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "player 1: style 0x0, device type 0x0, footer 0, buttons 0x0",
                    "player 2: style 0x4, device type 0x30, footer 4, buttons 0x2",
                    "player 3: style 0x8, device type 0x10, footer 2, buttons 0x4",
                    "player 4: style 0x10, device type 0x20, footer 3, buttons 0x8",
                    "player 5: style 0x1, device type 0x1, footer 12, buttons 0x10",
                    "handheld: style 0x2, device type 0xc, footer 4, buttons 0x1",
                ]
            );
        }

        /// The lines of `output` with the delta time of a six-axis state,
        /// "delta N ns", as "delta D ns" if N is the measured time between
        /// two updates of hid: 1 ms to 100 ms.
        fn with_measured_deltas(output: &[String]) -> Vec<String> {
            output
                .iter()
                .map(|line| {
                    let Some((head, rest)) = line.split_once("delta ") else {
                        return line.clone();
                    };
                    let (nanoseconds, tail) = rest.split_once(" ns").unwrap();
                    let measured =
                        (1_000_000..=100_000_000).contains(&nanoseconds.parse::<u64>().unwrap());
                    match measured {
                        true => format!("{head}delta D ns{tail}"),
                        false => line.clone(),
                    }
                })
                .collect()
        }

        /// motion reads the six-axis sensors of three players through the
        /// handles of libnx hidGetSixAxisSensorHandles, after
        /// StartSixAxisSensor (66), and stops them with StopSixAxisSensor
        /// (67). Each sensor has its motion in the LIFO of its style: the
        /// Pro Controller of player 1 in FullKey, the left and the right
        /// Joy-Con of player 2's pair in JoyDual, and the right Joy-Con of
        /// player 3 in JoyRight; the delta time is the time between two
        /// updates. Player 1 does not turn, so its angle is zero and its
        /// direction is the identity.
        #[test]
        fn motion_reaches_the_six_axis_sensors() {
            use smac::hid::{ControllerType, Motion};
            let run = run_nro_with_setup(&homebrew::nro("motion"), |kernel| {
                let input = kernel.hid_input();
                input.connect(1, Some(ControllerType::JoyConPair)).unwrap();
                input.connect(2, Some(ControllerType::JoyConRight)).unwrap();
                let motion = |acceleration, angular_velocity| Motion {
                    acceleration,
                    angular_velocity,
                };
                input.set_motion(0, 0, motion([0.5, 0.0, -1.0], [0.0; 3]));
                input.set_motion(1, 0, motion([0.0, 0.0, -1.0], [0.25, 0.0, 0.0]));
                input.set_motion(1, 1, motion([0.0, 1.0, 0.0], [0.0, 0.0, -0.5]));
                input.set_motion(2, 0, motion([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]));
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            let state = |name: &str, motion: &str| {
                format!("{name}: 1 state, {motion}, delta D ns, attributes 0x1")
            };
            assert_eq!(
                with_measured_deltas(&run.debug_output),
                [
                    state(
                        "player 1",
                        "acceleration 0.50 0.00 -1.00, angular velocity 0.00 0.00 0.00"
                    ),
                    "player 1: angle 0.00 0.00 0.00, direction 1.00 0.00 0.00 / 0.00 1.00 0.00 \
                     / 0.00 0.00 1.00"
                        .into(),
                    state(
                        "player 2 left",
                        "acceleration 0.00 0.00 -1.00, angular velocity 0.25 0.00 0.00"
                    ),
                    state(
                        "player 2 right",
                        "acceleration 0.00 1.00 0.00, angular velocity 0.00 0.00 -0.50"
                    ),
                    state(
                        "player 3",
                        "acceleration 0.00 0.00 1.00, angular velocity 1.00 0.00 0.00"
                    ),
                    "stopped".into(),
                ]
            );
        }

        /// The motion part of the milestone 14 test: a fake host gamepad
        /// with SDL sensor data drives the Pro Controller of player 1
        /// (smac::gamepads), and the program reads the converted motion:
        /// SDL m/s² and rad/s with y up become g and rotations per second
        /// with z down. Players 2 and 3 are at rest.
        #[test]
        fn gamepad_sensors_reach_the_six_axis_sensors() {
            use smac::gamepads::{GamepadEvent, GamepadPlayer, Gamepads, SensorKind};
            use smac::hid::ControllerType;
            use smac::mapping::Mapping;
            use std::f32::consts::TAU;
            let run = run_nro_with_setup(&homebrew::nro("motion"), |kernel| {
                let input = kernel.hid_input();
                input.connect(1, Some(ControllerType::JoyConPair)).unwrap();
                input.connect(2, Some(ControllerType::JoyConRight)).unwrap();
                let mut gamepads = Gamepads::new(
                    input,
                    vec![GamepadPlayer::new(0, Mapping::default_gamepad())],
                );
                gamepads.handle(GamepadEvent::Added {
                    id: 1,
                    name: "Fake Gamepad".into(),
                });
                let sensor = |kind, data| GamepadEvent::Sensor {
                    id: 1,
                    sensor: 0,
                    kind,
                    data,
                };
                let gravity = 9.80665;
                gamepads.handle(sensor(
                    SensorKind::Accelerometer,
                    [-gravity / 2.0, gravity, 0.0],
                ));
                gamepads.handle(sensor(SensorKind::Gyroscope, [TAU / 4.0, 0.0, -TAU / 2.0]));
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            let output = with_measured_deltas(&run.debug_output);
            assert_eq!(
                output[0],
                "player 1: 1 state, acceleration 0.50 0.00 -1.00, angular velocity 0.25 0.50 \
                 0.00, delta D ns, attributes 0x1"
            );
            assert_eq!(
                output[4],
                "player 3: 1 state, acceleration 0.00 0.00 -1.00, angular velocity 0.00 0.00 \
                 0.00, delta D ns, attributes 0x1"
            );
        }

        /// The rumble part of the milestone 14 test: rumble initializes the
        /// two vibration devices of player 1's Pro Controller
        /// (CreateActiveVibrationDeviceList 203 and its
        /// ActivateVibrationDevice 0), which are linear resonant actuators
        /// (1) on the left (1) and the right (2) (GetVibrationDeviceInfo
        /// 200). It sends a value to the left device (SendVibrationValue
        /// 201), then both values (SendVibrationValues 206), of which only
        /// the right one changes, so the waker of the fake host gamepad runs
        /// twice. The gamepad gets the motors of Ryujinx: the low-frequency
        /// motor from the low band of the right device (0.85 * 0xffff), and
        /// the high-frequency motor from the low band of the left device
        /// (0.15 * 0xffff).
        #[test]
        fn vibration_values_make_the_gamepad_rumble() {
            use smac::gamepads::{GamepadEvent, GamepadPlayer, Gamepads};
            use smac::hid::RumbleWaker;
            use smac::mapping::Mapping;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex};
            let gamepads = Arc::new(Mutex::new(Gamepads::new(
                smac::hid::Input::default(),
                Vec::new(),
            )));
            let wakes = Arc::new(AtomicUsize::new(0));
            let (setup_gamepads, counter) = (Arc::clone(&gamepads), Arc::clone(&wakes));
            let run = run_nro_with_setup(&homebrew::nro("rumble"), move |kernel| {
                let mut gamepads = setup_gamepads.lock().unwrap();
                let wake = move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                };
                gamepads.set_rumble_waker(Some(RumbleWaker(Arc::new(wake))));
                let player = GamepadPlayer::new(0, Mapping::default_gamepad());
                gamepads.set_players(kernel.hid_input(), vec![player]);
                gamepads.handle(GamepadEvent::Added {
                    id: 1,
                    name: "Fake Gamepad".into(),
                });
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "device 0: type 1, position 1",
                    "device 1: type 1, position 2",
                    "sent"
                ]
            );
            assert_eq!(wakes.load(Ordering::Relaxed), 2);
            assert_eq!(gamepads.lock().unwrap().rumble(), [(1, 55704, 9830)]);
        }

        /// The mouse part of the milestone 14 test: a fake host mouse in a
        /// window of 1280 by 720 pixels (smac::mouse) moves to the middle,
        /// presses the left button, turns the wheel one line up, moves to
        /// the top right corner, and releases the button; then the right
        /// button ends the program. The program activates the mouse
        /// (ActivateMouse 21), and reads the position, the moves since the
        /// last entry, the wheel moves and the buttons (libnx
        /// HidMouseButton) from the mouse LIFO.
        #[test]
        fn the_host_mouse_reaches_the_program() {
            use smac::mapping::MouseButton;
            use smac::mouse::Mouse;
            enum Event {
                Move(f64, f64),
                Button(MouseButton, bool),
                Wheel(f32),
            }
            let events = vec![
                Event::Move(640.0, 360.0),
                Event::Button(MouseButton::Left, true),
                Event::Wheel(1.0),
                Event::Move(1279.5, 0.0),
                Event::Button(MouseButton::Left, false),
                Event::Button(MouseButton::Right, true),
            ];
            let run = run_nro_feeding(&homebrew::nro("mouse"), events, |kernel| {
                let input = kernel.hid_input();
                input.connect_mouse(true);
                let mut mouse = Mouse::new(input);
                Box::new(move |event| match event {
                    Event::Move(x, y) => mouse.moved((x, y), (1280, 720)),
                    Event::Button(button, pressed) => mouse.button(button, pressed),
                    Event::Wheel(lines) => mouse.wheel((0.0, lines)),
                })
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "ready",
                    "x 640, y 360, moved 640 360, wheel 0 0, buttons 0x0",
                    "x 640, y 360, moved 640 360, wheel 0 0, buttons 0x1",
                    "x 640, y 360, moved 640 360, wheel 0 1, buttons 0x1",
                    "x 1279, y 0, moved 1279 0, wheel 0 0, buttons 0x1",
                    "x 1279, y 0, moved 1279 0, wheel 0 0, buttons 0x0",
                    "x 1279, y 0, moved 1279 0, wheel 0 0, buttons 0x2",
                ]
            );
        }

        /// The amiibo part of the milestone 14 test: amiibo initializes
        /// nfp:user (CreateUserInterface 0, Initialize 0), lists its device,
        /// the reader of player 1's Pro Controller (ListDevices 2, GetNpadId
        /// 21), attaches its events (17 and 18) and starts the detection
        /// (3). The test puts an amiibo on the reader: the program gets the
        /// activate event, the tag info (13: the UID, the protocol Type A
        /// and the tag type 2) and, after a mount (5), the model info (16:
        /// the character ID, variant, series, model number and figure
        /// type). Then the test takes the amiibo away: the program gets the
        /// deactivate event, GetModelInfo gives TagRemoved (0xc273), and
        /// the device state is TagRemoved (3). A mount before a tag gives
        /// WrongDeviceState (0x9273), a mount of another device type
        /// InvalidArgument (0x8273), and another device handle
        /// DeviceNotFound (0x8073). With the tag mounted, the program reads
        /// the common info (15), makes an application area (12), which a
        /// second time gives ApplicationAreaExist (0x15073), opens it (7;
        /// another access ID gives WrongApplicationAreaId, 0x13073), reads
        /// it (8), writes it (9) and flushes it (10): the file of the amiibo
        /// gets the area and two writes.
        #[test]
        fn an_amiibo_on_the_reader_reaches_the_program() {
            use smac::amiibo::Amiibo;
            // A plain dump, made here: the NTAG215 constants, a UID and an
            // amiibo ID.
            let mut dump = vec![0_u8; 540];
            dump[0x02..0x08].copy_from_slice(&[0x0f, 0xe0, 0xf1, 0x10, 0xff, 0xee]);
            dump[0x1d4..0x1dc].copy_from_slice(&[0x04, 0x11, 0x22, 0xbb, 0x33, 0x44, 0x55, 0x66]);
            dump[0x1dc..0x1e4].copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x02]);
            let amiibo = Amiibo::load(&dump, None).unwrap();
            let path = std::env::temp_dir().join(format!("smac-amiibo-{}.bin", std::process::id()));
            std::fs::write(&path, &dump).unwrap();
            let file = smac::nfp::AmiiboFile {
                path: path.clone(),
                keys: None,
            };
            let events = vec![Some((amiibo, file)), None];
            let run = run_nro_feeding(&homebrew::nro("amiibo"), events, |kernel| {
                let reader = kernel.nfc_reader();
                reader.set_program_id(Some(0x0100_0000_0000_1000));
                Box::new(move |amiibo| match amiibo {
                    Some((amiibo, file)) => reader.place(amiibo, Some(file)),
                    None => reader.remove(),
                })
            })
            .unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "devices 1, npad 0, state 1; mount without a tag 0x9273, of another type \
                     0x8273, other device 0x8073",
                    "ready",
                    "found: uid 04112233445566, length 7, protocol 1, type 2; character 0102, \
                     variant 3, series 7, number 1286, figure type 4",
                    "common: date 2000-1-1, writes 0, version 0, area size 0xd8",
                    "area: created 0x0, other ID 0x13073, again 0x15073, read 0xd8 bytes \"hello\"",
                    "removed: model info 0xc273, state 3",
                ]
            );
            // The flushes wrote the area and two writes to the file.
            let written = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            let amiibo = Amiibo::load(&written, None).unwrap();
            assert_eq!(amiibo.application_area_id(), Some(0xc0ffee));
            assert_eq!(&amiibo.application_area()[..8], b"world!\0\0");
            assert_eq!(written[0x29..0x2b], [0, 2]);
        }

        /// The milestone 12 test: a fake host gamepad drives player 1 with a
        /// mapping that swaps A and B of the default gamepad mapping. Its
        /// east button, A by default, reaches the
        /// program as B (0x2). Its left stick axis goes through the deadzone
        /// to 32767 and sets StickLRight (0x40000); its start button is Plus
        /// (0x400). Bits of libnx HidNpadButton.
        #[test]
        fn a_remapped_gamepad_button_reaches_the_program() {
            use smac::gamepads::GamepadEvent;
            use smac::mapping::{Button, GamepadAxis, GamepadButton, HostInput, Mapping, Target};
            let mut mapping = Mapping::default_gamepad();
            mapping.bindings.insert(
                Target::Button(Button::A),
                HostInput::Button(GamepadButton::South),
            );
            mapping.bindings.insert(
                Target::Button(Button::B),
                HostInput::Button(GamepadButton::East),
            );
            let button = |button, pressed| GamepadEvent::Button {
                id: 1,
                button,
                pressed,
            };
            let axis = |value| GamepadEvent::Axis {
                id: 1,
                axis: GamepadAxis::LeftX,
                value,
            };
            let events = [
                button(GamepadButton::East, true),
                axis(i16::MAX),
                button(GamepadButton::East, false),
                axis(0),
                button(GamepadButton::Start, true),
                button(GamepadButton::Start, false),
            ];
            let run = run_nro_with_gamepad(&homebrew::nro("keys"), mapping, &events).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "ready",
                    "buttons 0x2, left 0 0, right 0 0",
                    "buttons 0x40002, left 32767 0, right 0 0",
                    "buttons 0x40000, left 32767 0, right 0 0",
                    "buttons 0x0, left 0 0, right 0 0",
                    "buttons 0x400, left 0 0, right 0 0",
                    "buttons 0x0, left 0 0, right 0 0",
                ]
            );
        }

        /// The milestone 10 test: a fixed sequence of host key events reaches
        /// the program as the buttons and sticks of the Pro Controller, with
        /// the default keyboard mapping of Ryujinx (smac::keyboard): one stick
        /// key gives 32766, as in Ryujinx. Bits of libnx HidNpadButton: A
        /// 0x1, Plus 0x400, StickLUp 0x20000, StickRRight 0x400000.
        #[test]
        fn keys_reach_the_program_as_buttons() {
            let key = KeyEvent::new;
            let events = [
                key("KeyZ", true),
                key("KeyW", true),
                key("KeyZ", false),
                key("KeyL", true),
                key("KeyW", false),
                key("KeyL", false),
                key("Equal", true),
                key("Equal", false),
            ];
            let run = run_nro_with_keys(&homebrew::nro("keys"), &events).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "ready",
                    "buttons 0x1, left 0 0, right 0 0",
                    "buttons 0x20001, left 0 32766, right 0 0",
                    "buttons 0x20000, left 0 32766, right 0 0",
                    "buttons 0x420000, left 0 32766, right 32766 0",
                    "buttons 0x400000, left 0 0, right 32766 0",
                    "buttons 0x0, left 0 0, right 0 0",
                    "buttons 0x400, left 0 0, right 0 0",
                    "buttons 0x0, left 0 0, right 0 0",
                ]
            );
        }

        /// transfer_memory creates a transfer memory with no permission
        /// (svcCreateTransferMemory, 0x15), as libnx nvInitialize does: its
        /// pages have no permission and the Locked attribute (1). Then the
        /// Result codes, as Eden gives them (svc/svc_transfer_memory.cpp):
        ///
        /// 1. an address that is not page aligned: InvalidAddress (0xcc01);
        /// 2. no size: InvalidSize (0xca01);
        /// 3. read, write and execute: InvalidNewMemoryPermission (0xd801);
        /// 4. pages that are locked: InvalidCurrentMemory (0xd401);
        /// 5. svcCloseHandle of the transfer memory: success.
        ///
        /// After the close, the pages are read and write (3) again, without
        /// attributes, part of the heap block, and the program writes to
        /// them.
        #[test]
        fn transfer_memory_locks_its_pages_until_the_close() {
            let run = run_nro(&homebrew::nro("transfer_memory")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "locked: size 0x4000, permission 0, attribute 1",
                    "results: 0xcc01 0xca01 0xd801 0xd401 0x0",
                    "unlocked: permission 3, attribute 0",
                ]
            );
        }

        /// nvmap initializes nvdrv as libnx nvInitialize does (a transfer
        /// memory, Initialize 3, a clone of the session), opens /dev/nvmap and
        /// /dev/nvhost-ctrl (Open 0), and creates an nvmap object with libnx
        /// nvMapCreate (Ioctl 1: Create, Alloc, GetId): handle 4, with the ID
        /// of its handle, as in Ryujinx. nvMapLoadRemote opens it by its ID
        /// (FromId) and reads its size and kind (Param): 0x10000 bytes, kind
        /// Pitch (0). Then it closes the objects (Free), the devices (Close)
        /// and nvdrv, which waits for its transfer memory to unlock.
        #[test]
        fn nvmap_creates_an_object_for_a_buffer() {
            let run = run_nro(&homebrew::nro("nvmap")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "init: result 0x0",
                    "create: result 0x0, handle 4, id 4",
                    "remote: result 0x0, handle 4, size 0x10000, kind 0",
                    "closed",
                ]
            );
        }

        /// The pixel of frame `frame` at (x, y) of the test homebrew display:
        /// red is the low byte of x, green the low byte of y, and blue has the
        /// high bits of x, y and the frame.
        fn display_pattern(x: u32, y: u32, frame: u32) -> [u8; 4] {
            let blue = x >> 8 | (y >> 8) << 3 | frame << 5;
            [x as u8, y as u8, blue as u8, 0xff]
        }

        /// display opens the default display of vi:u (display 0), creates a
        /// stray layer (layer 1, binder 1) and its window, and makes a libnx
        /// framebuffer of two 1280 by 720 buffers with a linear buffer. It
        /// draws a pattern into four frames; libnx converts each one to the
        /// block-linear layout and queues it. The compositor shows them in
        /// order, as RGBA rows. The dequeues of frames 3 and 4 wait until the
        /// compositor releases frames 1 and 2, so it shows at least those
        /// two before the program ends.
        #[test]
        fn display_shows_the_frames_of_a_framebuffer() {
            let (run, frames) = run_nro_with_frames(&homebrew::nro("display")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "window: result 0x0, display 0, layer 1, binder 1",
                    "framebuffer: result 0x0",
                    "frame 0 queued",
                    "frame 1 queued",
                    "frame 2 queued",
                    "frame 3 queued",
                    "closed",
                ]
            );
            assert!((2..=4).contains(&frames.len()), "{} frames", frames.len());
            for (index, frame) in frames.iter().enumerate() {
                assert_eq!(frame.number, index as u64 + 1);
                assert_eq!((frame.width, frame.height), (1280, 720));
                let expected: Vec<u8> = (0..720)
                    .flat_map(|y| (0..1280).map(move |x| (x, y)))
                    .flat_map(|(x, y)| display_pattern(x, y, index as u32))
                    .collect();
                assert!(frame.rgba() == expected, "frame {} differs", frame.number);
            }
        }

        /// event gets a readable event from smac:t, and waits for it with
        /// svcWaitSynchronization (0x18):
        ///
        /// 1. not signaled, with a timeout of 0: TimedOut (0xea01);
        /// 2. after the service signals it: success, index 0;
        /// 3. svcResetSignal (0x17): success;
        /// 4. again, not signaled: InvalidState (0xfa01, Eden
        ///    KReadableEvent::Reset);
        /// 5. no handle: InvalidHandle (0xe401).
        ///
        /// Then a second thread waits for the event, and wakes when the main
        /// thread has the service signal it.
        #[test]
        fn event_wakes_its_waiting_threads() {
            let run = run_nro(&homebrew::nro("event")).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "results: 0xea01 0x0 0x0 0xfa01 0xe401, index 0",
                    "signal",
                    "waiter: result 0x0, index 0",
                ]
            );
        }

        /// The files of the host folder `folder`, as files of a package, with
        /// their paths from `folder`.
        fn package_files(folder: &Path, prefix: &str, files: &mut Vec<TestFile>) {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                let path = format!("{prefix}{name}");
                if entry.file_type().unwrap().is_dir() {
                    package_files(&entry.path(), &format!("{path}/"), files);
                } else {
                    let bytes = fs::read(entry.path()).unwrap();
                    files.push(TestFile::new(&path, &bytes, false));
                }
            }
        }

        /// Step 8a: the test ExeFS read_romfs runs from a NUP with a base
        /// package and an update. The base has the ExeFS, with main in a
        /// zstd frame, and the RomFS with an old hello.txt. The update has
        /// the new hello.txt in a zstd frame, which the program reads.
        #[test]
        fn read_romfs_runs_from_a_nup_with_an_update() {
            let folder = homebrew::exefs("read_romfs");
            let mut files = Vec::new();
            package_files(&folder.join("exefs"), "exefs/", &mut files);
            package_files(&folder.join("romfs"), "romfs/", &mut files);
            for file in &mut files {
                file.zstd = file.path == "exefs/main";
            }
            let hello = files
                .iter_mut()
                .find(|file| file.path == "romfs/hello.txt")
                .unwrap();
            let text = std::mem::replace(&mut hello.bytes, b"An old text.\n".to_vec());
            let base = TestPackage {
                kind: BASE,
                version: 0,
                files,
            };
            let update = TestPackage {
                kind: UPDATE,
                version: 0x10000,
                files: vec![TestFile::new("romfs/hello.txt", &text, true)],
            };
            let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("read_romfs.nup");
            fs::write(&path, nup(&[base, update], raw_block_frame)).unwrap();
            let program = smac::program::load(&path).unwrap();
            let (run, _) = run_program(&program, Trace::default(), DEADLINE).unwrap();
            run.result.unwrap();
            assert!(run.exited);
            assert_eq!(
                run.debug_output,
                [
                    "main started",
                    "Hello from the RomFS of a test ExeFS.\n",
                    "A file in a folder of the RomFS.\n"
                ]
            );
        }
    }
}

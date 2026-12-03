// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The time services: time:u, with the clocks and the time zones.
//!
//! libnx timeInitialize (time.c) gets the user, network and local system
//! clocks, the steady clock and the time zone service as output objects
//! of time:u (commands 0 to 4), and maps the shared memory of the clocks
//! (command 20, [6.0.0+]). It then reads the clocks from the shared
//! memory, not with commands of the clock objects. The command IDs are
//! those of libnx time.c and the Switchbrew PSC services page.
//!
//! The steady clock counts the time since the process started: its base
//! time is 0, so its time point is the system counter in seconds. The
//! system clocks give the UTC time of the host.

use std::fs::File;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::memory_map::Permission;
use crate::service::{Command, Context, Service};
use crate::tz::{self, LocalTime, RULE_SIZE, Rule, TzError};
use crate::tzdata;

/// Results of the time services (module 116), from Ryujinx
/// (Services/Time/ResultCode.cs) and Eden (psc/time/errors.h).
pub const RESULT_OVERFLOW: u32 = 201 << 9 | 116;
pub const RESULT_TIME_ZONE_OUT_OF_RANGE: u32 = 902 << 9 | 116;
pub const RESULT_TIME_ZONE_PARSE_FAILED: u32 = 903 << 9 | 116;
pub const RESULT_TIME_ZONE_NOT_FOUND: u32 = 989 << 9 | 116;

/// The location of the device: "UTC", the default time zone of Ryujinx
/// (ConfigurationState.cs, System.TimeZone).
pub const DEVICE_LOCATION: &str = "UTC";

/// The size of a LocationName: a zero-terminated name in 0x24 bytes.
const LOCATION_NAME_SIZE: usize = 0x24;

/// The shared memory of the clocks: 0x1000 bytes that libnx maps
/// read-only. Each object has a u32 counter at its offset, and two copies
/// of the object after 8 bytes; the counter picks the copy (libnx time.c,
/// _timeReadSharedmemObj; Ryujinx TimeSharedMemory.cs). The counter is 0,
/// so the first copy holds each object.
const SHARED_MEMORY_SIZE: u64 = 0x1000;
/// The offsets of the steady clock (StandardSteadyClockTimePointType),
/// the local system clock (SystemClockContext), which libnx also reads
/// for the user clock, and the network system clock (libnx time.c).
const STEADY_CLOCK_OFFSET: usize = 0x00;
const LOCAL_CLOCK_OFFSET: usize = 0x38;
const NETWORK_CLOCK_OFFSET: usize = 0x80;
/// The offset of the ContinuousAdjustmentTimePoint (Eden psc/time/
/// shared_memory.h, continuous_adjustment_time_points), of 0x38 bytes.
const CONTINUOUS_ADJUSTMENT_OFFSET: usize = 0xd0;
const CONTINUOUS_ADJUSTMENT_SIZE: usize = 0x38;

/// The clocks of a process: the uptime and the UTC time of the host
/// after 1970 when a program first asked for them, and the source ID of
/// the steady clock.
#[derive(Clone, Copy, Debug)]
struct Clocks {
    uptime: Duration,
    now: Duration,
    source_id: [u8; 16],
}

impl Clocks {
    /// The SystemClockContext of the local and network clocks (libnx
    /// time.h, TimeSystemClockContext): the offset from the steady clock
    /// and the steady time point when the clock had it, both in seconds,
    /// then the source ID.
    fn context(&self) -> [u8; 0x20] {
        let time_point = self.uptime.as_secs() as i64;
        let offset = self.now.as_secs() as i64 - time_point;
        let mut bytes = [0; 0x20];
        bytes[0..8].copy_from_slice(&offset.to_le_bytes());
        bytes[8..16].copy_from_slice(&time_point.to_le_bytes());
        bytes[16..32].copy_from_slice(&self.source_id);
        bytes
    }
}

/// The static service of the time services. Its sessions share the
/// clocks of the process.
#[derive(Default)]
pub struct StaticService {
    clocks: Arc<Mutex<Option<Clocks>>>,
}

/// Adds the static service; its sessions share one set of clocks.
pub fn register(registry: &mut crate::service::Registry) {
    let clocks = Arc::new(Mutex::new(None));
    registry.register_with(move || StaticService {
        clocks: clocks.clone(),
    });
}

impl StaticService {
    fn system_clock(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(SystemClock));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    fn steady_clock(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(SteadyClock));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    fn time_zone_service(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(TimeZoneService));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// The clocks of the process, which the first call makes.
    fn clocks(&self, context: &dyn Context) -> Result<Clocks, Error> {
        let mut clocks = self.clocks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(clocks) = *clocks {
            return Ok(clocks);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Unsupported("a host clock before 1970".into()))?;
        let made = Clocks {
            uptime: context.uptime(),
            now,
            source_id: random_uuid()?,
        };
        *clocks = Some(made);
        Ok(made)
    }

    /// GetClockSnapshot (400): takes a u8 TimeType, and writes a
    /// ClockSnapshot of 0xd0 bytes to an output buffer of type 0x1A (Eden
    /// psc/time/static.cpp, GetClockSnapshotImpl, and common.h): the user
    /// and network clock contexts, their times and calendar times in the
    /// rule of the device, the steady time point, the location of the
    /// device, the automatic correction (false) and the TimeType.
    fn clock_snapshot(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const COMMAND: &str = "GetClockSnapshot";
        let kind = *request
            .data
            .first()
            .ok_or_else(|| input_error(COMMAND, request))?;
        let buffer = request
            .receive_list
            .first()
            .filter(|buffer| buffer.size >= CLOCK_SNAPSHOT_SIZE as u64)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "{COMMAND} without an output buffer of {CLOCK_SNAPSHOT_SIZE:#x} bytes"
                ))
            })?;
        let clocks = self.clocks(context)?;
        let clock_context = clocks.context();
        let steady = context.uptime().as_secs() as i64;
        let offset = i64::from_le_bytes(clock_context[0..8].try_into().unwrap());
        let time = offset + steady;
        let calendar = match calendar_bytes(device_rule().local_time(time)) {
            Ok(calendar) => calendar,
            Err(result) => return Ok(Reply::with_result(result)),
        };
        let mut snapshot = vec![0; CLOCK_SNAPSHOT_SIZE];
        snapshot[0x00..0x20].copy_from_slice(&clock_context);
        snapshot[0x20..0x40].copy_from_slice(&clock_context);
        snapshot[0x40..0x48].copy_from_slice(&time.to_le_bytes());
        snapshot[0x48..0x50].copy_from_slice(&time.to_le_bytes());
        snapshot[0x50..0x58].copy_from_slice(&calendar[0..8]);
        snapshot[0x58..0x60].copy_from_slice(&calendar[0..8]);
        snapshot[0x60..0x78].copy_from_slice(&calendar[8..0x20]);
        snapshot[0x78..0x90].copy_from_slice(&calendar[8..0x20]);
        snapshot[0x90..0x98].copy_from_slice(&steady.to_le_bytes());
        snapshot[0x98..0xa8].copy_from_slice(&clocks.source_id);
        let location = DEVICE_LOCATION.as_bytes();
        snapshot[0xa8..0xa8 + location.len()].copy_from_slice(location);
        snapshot[0xcd] = kind;
        context.write(buffer.address, &snapshot)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetSharedMemoryNativeHandle: a copy handle to the shared memory of
    /// the clocks.
    fn shared_memory(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let Clocks {
            uptime,
            now,
            source_id,
        } = self.clocks(context)?;
        let contents = || clock_memory(uptime, now, source_id);
        let handle =
            context.shared_memory("time", SHARED_MEMORY_SIZE, Permission::READ, &contents)?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }
}

impl Service for StaticService {
    const NAME: &'static str = "time:u";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetStandardUserSystemClock",
            handler: StaticService::system_clock,
        },
        Command {
            id: 1,
            name: "GetStandardNetworkSystemClock",
            handler: StaticService::system_clock,
        },
        Command {
            id: 2,
            name: "GetStandardSteadyClock",
            handler: StaticService::steady_clock,
        },
        Command {
            id: 3,
            name: "GetTimeZoneService",
            handler: StaticService::time_zone_service,
        },
        Command {
            id: 4,
            name: "GetStandardLocalSystemClock",
            handler: StaticService::system_clock,
        },
        Command {
            id: 20,
            name: "GetSharedMemoryNativeHandle",
            handler: StaticService::shared_memory,
        },
        Command {
            id: 400,
            name: "GetClockSnapshot",
            handler: StaticService::clock_snapshot,
        },
    ];
}

/// A system clock. libnx reads it from the shared memory, so it has no
/// commands yet.
pub struct SystemClock;

impl Service for SystemClock {
    const NAME: &'static str = "ISystemClock";
    const COMMANDS: &'static [Command<Self>] = &[];
}

/// The steady clock. libnx reads it from the shared memory, so it has no
/// commands yet.
pub struct SteadyClock;

impl Service for SteadyClock {
    const NAME: &'static str = "ISteadyClock";
    const COMMANDS: &'static [Command<Self>] = &[];
}

/// The bytes at the start of the shared memory of the clocks, at
/// `uptime` after the start of the process, when the UTC time of the host
/// is `now` after 1970. The clocks have the source `source_id`.
fn clock_memory(uptime: Duration, now: Duration, source_id: [u8; 16]) -> Vec<u8> {
    let mut bytes = vec![0; CONTINUOUS_ADJUSTMENT_OFFSET + 8 + 2 * CONTINUOUS_ADJUSTMENT_SIZE];
    let mut put = |offset: usize, value: &[u8]| {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    };
    // StandardSteadyClockTimePointType: the base time in nanoseconds,
    // then the source ID.
    put(STEADY_CLOCK_OFFSET + 8, &0_i64.to_le_bytes());
    put(STEADY_CLOCK_OFFSET + 16, &source_id);
    // SystemClockContext: the offset of the clock from the steady clock,
    // then the steady time point when the clock had the offset, both in
    // seconds, then the source ID. libnx adds the offset to the time point
    // of the steady clock: (base time + counter in ns) / 10^9 seconds.
    let time_point = uptime.as_secs() as i64;
    let offset = now.as_secs() as i64 - time_point;
    for clock in [LOCAL_CLOCK_OFFSET, NETWORK_CLOCK_OFFSET] {
        put(clock + 8, &offset.to_le_bytes());
        put(clock + 16, &time_point.to_le_bytes());
        put(clock + 24, &source_id);
    }
    // ContinuousAdjustmentTimePoint (Eden psc/time/common.h: the s64s
    // rtc_offset, diff_scale, shift_amount, lower and upper, then the clock
    // source ID at 0x28), as Eden sets it up with the steady clock (psc/time/service_manager.cpp, SetupStandardSteadyClockCore;
    // clocks/standard_steady_clock_core.cpp, SetContinuousAdjustment): the
    // uptime in nanoseconds as the RTC offset, a scale and a shift of 0,
    // the boot time (the base time, 0) as the lower and the upper bounds,
    // and the source ID of the steady clock. The automatic correction flag
    // at 0xc8 stays false.
    let adjustment = CONTINUOUS_ADJUSTMENT_OFFSET + 8;
    put(adjustment, &(uptime.as_nanos() as i64).to_le_bytes());
    put(adjustment + 0x28, &source_id);
    bytes
}

/// A random UUID for the source of the clocks: the source changes when
/// the console starts.
fn random_uuid() -> Result<[u8; 16], Error> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| Error::Unsupported(format!("cannot read /dev/urandom: {error}")))?;
    Ok(bytes)
}

/// The time zone service.
pub struct TimeZoneService;

impl TimeZoneService {
    /// GetDeviceLocationName: the LocationName of the device.
    fn device_location_name(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut data = vec![0; LOCATION_NAME_SIZE];
        data[..DEVICE_LOCATION.len()].copy_from_slice(DEVICE_LOCATION.as_bytes());
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// LoadTimeZoneRule: takes a LocationName, and writes the rule of its
    /// zone to the receive buffer. A name with no zone is
    /// TimeZoneNotFound, as in Ryujinx (TimeZoneContentManager.cs,
    /// GetTimeZoneBinary).
    fn load_time_zone_rule(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let name = request
            .bytes::<LOCATION_NAME_SIZE>(0)
            .ok_or_else(|| input_error("LoadTimeZoneRule", request))?;
        let buffer = request.receives.first().ok_or_else(|| {
            Error::Unsupported("LoadTimeZoneRule without a receive buffer".into())
        })?;
        rule_buffer_size("LoadTimeZoneRule", buffer.size)?;
        let name = &name[..name
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(name.len())];
        let Some(zone) = std::str::from_utf8(name).ok().and_then(tzdata::zone) else {
            return Ok(Reply::with_result(RESULT_TIME_ZONE_NOT_FOUND));
        };
        let Some(rule) = tz::parse(zone) else {
            return Ok(Reply::with_result(RESULT_TIME_ZONE_PARSE_FAILED));
        };
        context.write(buffer.address, &rule.to_bytes())?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// ToCalendarTime: takes a POSIX time and the rule in the send buffer,
    /// and gives the CalendarTime and the CalendarAdditionalInfo.
    fn calendar_time(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let time = posix_time("ToCalendarTime", request)?;
        let buffer = request
            .sends
            .first()
            .ok_or_else(|| Error::Unsupported("ToCalendarTime without a send buffer".into()))?;
        rule_buffer_size("ToCalendarTime", buffer.size)?;
        let mut bytes = [0; RULE_SIZE];
        context.read(buffer.address, &mut bytes)?;
        Ok(calendar_reply(Rule::from_bytes(&bytes).local_time(time)))
    }

    /// ToCalendarTimeWithMyRule: as ToCalendarTime, with the rule of the
    /// location of the device.
    fn calendar_time_with_my_rule(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let time = posix_time("ToCalendarTimeWithMyRule", request)?;
        Ok(calendar_reply(device_rule().local_time(time)))
    }
}

impl Service for TimeZoneService {
    const NAME: &'static str = "ITimeZoneService";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetDeviceLocationName",
            handler: TimeZoneService::device_location_name,
        },
        Command {
            id: 4,
            name: "LoadTimeZoneRule",
            handler: TimeZoneService::load_time_zone_rule,
        },
        Command {
            id: 100,
            name: "ToCalendarTime",
            handler: TimeZoneService::calendar_time,
        },
        Command {
            id: 101,
            name: "ToCalendarTimeWithMyRule",
            handler: TimeZoneService::calendar_time_with_my_rule,
        },
    ];
}

fn input_error(command: &str, request: &Request) -> Error {
    Error::Unsupported(format!(
        "{command} with {} bytes of input",
        request.data.len()
    ))
}

/// The i64 POSIX time at the start of the input of `command`.
fn posix_time(command: &str, request: &Request) -> Result<i64, Error> {
    request
        .bytes::<8>(0)
        .map(i64::from_le_bytes)
        .ok_or_else(|| input_error(command, request))
}

/// A rule buffer must hold a TimeZoneRule; Ryujinx reads one from it
/// (ITimeZoneServiceForGlue.cs and ITimeZoneServiceForPsc.cs).
fn rule_buffer_size(command: &str, size: u64) -> Result<(), Error> {
    if size < RULE_SIZE as u64 {
        return Err(Error::Unsupported(format!(
            "{command} with a rule buffer of {size:#x} bytes, less than a TimeZoneRule"
        )));
    }
    Ok(())
}

/// The size of a ClockSnapshot (Eden psc/time/common.h).
const CLOCK_SNAPSHOT_SIZE: usize = 0xd0;

/// The time zone rule of the location of the device.
fn device_rule() -> Rule {
    tzdata::zone(DEVICE_LOCATION)
        .and_then(tz::parse)
        .expect("the time zone database has the zone of the device")
}

/// The reply of ToCalendarTime: a CalendarTime and a
/// CalendarAdditionalInfo (libnx time.h), as Eden fills them
/// (psc/time/time_zone.cpp, ToCalendarTimeImpl); or the Result of the
/// error.
fn calendar_reply(time: Result<LocalTime, TzError>) -> Reply {
    match calendar_bytes(time) {
        Ok(data) => Reply {
            data,
            ..Reply::default()
        },
        Err(result) => Reply::with_result(result),
    }
}

/// The CalendarTime and CalendarAdditionalInfo of `time`, 0x20 bytes, or
/// the Result of the error.
fn calendar_bytes(time: Result<LocalTime, TzError>) -> Result<Vec<u8>, u32> {
    let time = match time {
        Ok(time) => time,
        Err(TzError::OutOfRange) => return Err(RESULT_TIME_ZONE_OUT_OF_RANGE),
        Err(TzError::Overflow) => return Err(RESULT_OVERFLOW),
    };
    let mut data = vec![0; 0x20];
    // CalendarTime: the year as an s16, then u8 month (1 to 12), day,
    // hour, minute and second.
    data[0..2].copy_from_slice(&((time.year + 1900) as i16).to_le_bytes());
    for (i, value) in [
        time.month + 1,
        time.day,
        time.hour,
        time.minute,
        time.second,
    ]
    .into_iter()
    .enumerate()
    {
        data[2 + i] = value as u8;
    }
    // CalendarAdditionalInfo: the weekday, the day of the year, the
    // abbreviation in 8 bytes with a terminating zero, DST and the UT
    // offset.
    data[8..12].copy_from_slice(&(time.weekday as u32).to_le_bytes());
    data[12..16].copy_from_slice(&(time.yearday as u32).to_le_bytes());
    let name = &time.abbreviation[..time.abbreviation.len().min(7)];
    data[16..16 + name.len()].copy_from_slice(name);
    data[24..28].copy_from_slice(&u32::from(time.isdst).to_le_bytes());
    data[28..32].copy_from_slice(&time.utoff.to_le_bytes());
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;

    /// The client of a test request: its memory by address, the output
    /// objects, and the shared memory that the service asked for.
    #[derive(Default)]
    struct Client {
        memory: BTreeMap<u64, Vec<u8>>,
        objects: Vec<Box<dyn Session>>,
        shared: Vec<(&'static str, u64, Permission, Vec<u8>)>,
    }

    impl Context for Client {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            unreachable!("the time services open no services")
        }

        fn output_object(&mut self, object: Box<dyn Session>) {
            self.objects.push(object);
        }

        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            self.memory.insert(address, bytes.to_vec());
            Ok(())
        }

        fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
            bytes.copy_from_slice(&self.memory[&address][..bytes.len()]);
            Ok(())
        }

        fn uptime(&self) -> Duration {
            Duration::from_millis(5700)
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
            self.shared.push((name, size, permission, contents()));
            Ok(0x77)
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

    fn request(command: u32, data: &[u8]) -> Request {
        Request {
            message_type: 4,
            command,
            data: data.to_vec(),
            ..Request::default()
        }
    }

    fn location(name: &str) -> Vec<u8> {
        let mut bytes = vec![0; LOCATION_NAME_SIZE];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        bytes
    }

    const RULE_ADDRESS: u64 = 0x1000;

    fn rule_buffer() -> Vec<Buffer> {
        vec![Buffer {
            address: RULE_ADDRESS,
            size: RULE_SIZE as u64,
        }]
    }

    /// GetClockSnapshot writes the two clock contexts, the time and its
    /// calendar time in UTC twice, the steady time point, the source ID,
    /// the location and the TimeType.
    #[test]
    fn the_clock_snapshot_has_the_clocks_and_the_calendar() {
        let mut client = Client::default();
        let mut service = StaticService::default();
        let get = Request {
            receive_list: vec![Buffer {
                address: 0x2000,
                size: CLOCK_SNAPSHOT_SIZE as u64,
            }],
            ..request(400, &[1])
        };
        let reply = service.invoke(&mut client, &get).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let snapshot = &client.memory[&0x2000];
        let i64_at = |at: usize| i64::from_le_bytes(snapshot[at..at + 8].try_into().unwrap());
        assert_eq!(snapshot[0x00..0x20], snapshot[0x20..0x40]);
        // The steady time point of the contexts, and of the snapshot.
        assert_eq!(i64_at(0x08), 5);
        assert_eq!(i64_at(0x90), 5);
        let time = i64_at(0x00) + 5;
        assert_eq!(i64_at(0x40), time);
        assert_eq!(i64_at(0x48), time);
        // The hour, minute and second of the calendar times.
        let day = time.rem_euclid(86_400);
        let clock = [day / 3600, day / 60 % 60, day % 60].map(|value| value as u8);
        assert_eq!(snapshot[0x54..0x57], clock);
        assert_eq!(snapshot[0x5c..0x5f], clock);
        assert_eq!(snapshot[0x98..0xa8], snapshot[0x10..0x20]);
        assert_eq!(&snapshot[0xa8..0xac], b"UTC\0");
        assert_eq!(snapshot[0xcd], 1);
    }

    #[test]
    fn the_static_service_gives_the_clocks_and_the_time_zone_service() {
        let mut client = Client::default();
        let mut service = StaticService::default();
        for command in 0..5 {
            let reply = service.invoke(&mut client, &request(command, &[])).unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
        }
        let names: Vec<_> = client
            .objects
            .iter()
            .map(|object| object.service_name())
            .collect();
        assert_eq!(
            names,
            [
                "ISystemClock",
                "ISystemClock",
                "ISteadyClock",
                "ITimeZoneService",
                "ISystemClock"
            ]
        );
        let reply = service.invoke(&mut client, &request(20, &[])).unwrap();
        assert_eq!(reply.copy_handles, [0x77]);
        let (name, size, permission, _) = &client.shared[0];
        assert_eq!(
            (*name, *size, *permission),
            ("time", 0x1000, Permission::READ)
        );
    }

    /// libnx reads the time as the offset of the system clock plus the
    /// steady clock, (base time + counter in ns) / 10^9.
    #[test]
    fn the_clock_memory_gives_the_host_time_from_the_steady_clock() {
        let uptime = Duration::from_millis(5700);
        let now = Duration::from_millis(1_700_000_000_300);
        let id = [7; 16];
        let bytes = clock_memory(uptime, now, id);
        let i64_at =
            |offset: usize| i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        // The counters are 0, and the steady clock has base time 0.
        assert_eq!(i64_at(0), 0);
        assert_eq!(i64_at(8), 0);
        assert_eq!(bytes[16..32], id);
        for clock in [0x38, 0x80] {
            assert_eq!(i64_at(clock), 0);
            assert_eq!(i64_at(clock + 8), 1_699_999_995);
            assert_eq!(i64_at(clock + 16), 5);
            assert_eq!(bytes[clock + 24..clock + 40], id);
            let steady = (i64_at(8) + uptime.as_nanos() as i64) / 1_000_000_000;
            assert_eq!(i64_at(clock + 8) + steady, 1_700_000_000);
        }
        // The continuous adjustment: the uptime, then four 0s, and the
        // source.
        assert_eq!(i64_at(0xd8), 5_700_000_000);
        assert_eq!(bytes[0xe0..0x100], [0; 0x20]);
        assert_eq!(bytes[0x100..0x110], id);
    }

    #[test]
    fn a_time_zone_rule_loads_and_converts_times() {
        let mut client = Client::default();
        let mut service = TimeZoneService;
        let mut load = request(4, &location("Europe/Berlin"));
        load.receives = rule_buffer();
        let reply = service.invoke(&mut client, &load).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        let expected = tz::parse(tzdata::zone("Europe/Berlin").unwrap()).unwrap();
        assert_eq!(client.memory[&RULE_ADDRESS], expected.to_bytes());
        let mut convert = request(100, &1_719_835_200_i64.to_le_bytes());
        convert.sends = rule_buffer();
        let reply = service.invoke(&mut client, &convert).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        // 2024-07-01 14:00:00, Monday, day 182, "CEST", DST, UTC+2.
        let mut data = 2024_i16.to_le_bytes().to_vec();
        data.extend_from_slice(&[7, 1, 14, 0, 0, 0]);
        data.extend_from_slice(&1_u32.to_le_bytes());
        data.extend_from_slice(&182_u32.to_le_bytes());
        data.extend_from_slice(b"CEST\0\0\0\0");
        data.extend_from_slice(&1_u32.to_le_bytes());
        data.extend_from_slice(&7200_i32.to_le_bytes());
        assert_eq!(reply.data, data);
    }

    #[test]
    fn time_zone_errors_give_their_results() {
        let mut client = Client::default();
        let mut service = TimeZoneService;
        let mut load = request(4, &location("Nowhere/Town"));
        load.receives = rule_buffer();
        let reply = service.invoke(&mut client, &load).unwrap();
        assert_eq!(reply.result, RESULT_TIME_ZONE_NOT_FOUND);
        assert!(client.memory.is_empty());
        // A rule with 129 types.
        let mut bad = tz::parse(tzdata::zone("UTC").unwrap()).unwrap();
        bad.typecnt = 129;
        client.memory.insert(RULE_ADDRESS, bad.to_bytes());
        let mut convert = request(100, &0_i64.to_le_bytes());
        convert.sends = rule_buffer();
        let reply = service.invoke(&mut client, &convert).unwrap();
        assert_eq!(reply.result, RESULT_TIME_ZONE_OUT_OF_RANGE);
        let reply = service
            .invoke(&mut client, &request(101, &i64::MAX.to_le_bytes()))
            .unwrap();
        assert_eq!(reply.result, RESULT_OVERFLOW);
        // A buffer too small for a rule, and no input.
        load.receives[0].size = 0x3fff;
        let error = service.invoke(&mut client, &load).unwrap_err();
        assert!(
            error.to_string().contains("rule buffer of 0x3fff bytes"),
            "{error}"
        );
        let error = service.invoke(&mut client, &request(100, &[])).unwrap_err();
        assert!(
            error.to_string().contains("ToCalendarTime with 0 bytes"),
            "{error}"
        );
    }

    #[test]
    fn the_device_is_in_utc() {
        let mut client = Client::default();
        let mut service = TimeZoneService;
        let reply = service.invoke(&mut client, &request(0, &[])).unwrap();
        assert_eq!(reply.data, location("UTC"));
        let reply = service
            .invoke(&mut client, &request(101, &0_i64.to_le_bytes()))
            .unwrap();
        // 1970-01-01 00:00:00, Thursday.
        assert_eq!(reply.data[..8], [0xb2, 0x07, 1, 1, 0, 0, 0, 0]);
        assert_eq!(reply.data[8..12], 4_u32.to_le_bytes());
        assert_eq!(reply.data[16..24], *b"UTC\0\0\0\0\0");
    }
}

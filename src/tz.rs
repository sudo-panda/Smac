// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Time zone rules: a zone file (TZif, RFC 8536) parsed into a `Rule`, and
//! the local time of a POSIX time under a rule.
//!
//! The Horizon time services use the code of tzcode (localtime.c, public
//! domain) for this, and give the guest its `struct state` as the 0x4000
//! bytes of a TimeZoneRule. This module is a port of tzcode 2022g
//! (https://data.iana.org/time-zones/releases/tzcode2022g.tar.gz), the
//! last release whose `struct state` has the fields of the TimeZoneRule:
//! tzloadbody, tzparse with its helpers, localsub and timesub, without
//! leap seconds, which the TimeZoneRule has no room for. The limits are
//! those of Horizon, and the layout of the bytes is that of Eden
//! (externals/tz/tz/tz.h, struct Rule): the C layout of the struct.

/// The limits of a rule: TZ_MAX_TIMES, TZ_MAX_TYPES and TZ_MAX_CHARS of
/// Eden (tz.h) and Ryujinx (TimeZoneRule.cs).
pub const MAX_TIMES: usize = 1000;
pub const MAX_TYPES: usize = 128;
pub const MAX_CHARS: usize = 50;
/// The size of the chars array: tzcode's max(TZ_MAX_CHARS + CHARS_EXTRA,
/// sizeof "UTC", 2 * (MY_TZNAME_MAX + 1)), with MY_TZNAME_MAX 255.
pub const CHARS_SIZE: usize = 512;
/// The bytes after the chars that tzcode clears: sizeof "-00" - 1.
const CHARS_EXTRA: usize = 3;
/// TZ_MAX_LEAPS of tzcode: the limit that tzloadbody checks.
const MAX_LEAPS: i64 = 50;

/// The size of a TimeZoneRule in guest memory.
pub const RULE_SIZE: usize = 0x4000;
/// The offsets of the fields of a TimeZoneRule (Eden, tz.h).
const ATS_OFFSET: usize = 0x10;
const TYPES_OFFSET: usize = ATS_OFFSET + 8 * MAX_TIMES;
const TTIS_OFFSET: usize = TYPES_OFFSET + MAX_TIMES;
const TTINFO_SIZE: usize = 0x10;
const CHARS_OFFSET: usize = TTIS_OFFSET + TTINFO_SIZE * MAX_TYPES;
const DEFAULT_TYPE_OFFSET: usize = CHARS_OFFSET + CHARS_SIZE;

const SECS_PER_MIN: i64 = 60;
const MINS_PER_HOUR: i64 = 60;
const SECS_PER_HOUR: i64 = 3600;
const HOURS_PER_DAY: i64 = 24;
const SECS_PER_DAY: i64 = 86400;
const DAYS_PER_WEEK: i64 = 7;
const DAYS_PER_NORMAL_YEAR: i64 = 365;
const DAYS_PER_LEAP_YEAR: i64 = 366;
const MONS_PER_YEAR: i64 = 12;
const YEARS_PER_REPEAT: i64 = 400;
const DAYS_PER_REPEAT: i64 = 400 * 365 + 100 - 4 + 1;
const SECS_PER_REPEAT: i64 = DAYS_PER_REPEAT * SECS_PER_DAY;
const AVG_SECS_PER_YEAR: i64 = SECS_PER_REPEAT / YEARS_PER_REPEAT;
const EPOCH_YEAR: i64 = 1970;
const TM_YEAR_BASE: i64 = 1900;
/// TM_MONDAY: tm_wday of the base of the weekday formula of timesub.
const TM_WDAY_BASE: i64 = 1;
/// The DST rules of a TZ string with a DST name and no rules
/// (TZDEFRULESTRING).
const DEFAULT_RULES: &[u8] = b",M3.2.0,M11.1.0";

const MONTH_LENGTHS: [[i64; 12]; 2] = [
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
    [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
];
const YEAR_LENGTHS: [i64; 2] = [DAYS_PER_NORMAL_YEAR, DAYS_PER_LEAP_YEAR];

fn is_leap(year: i64) -> usize {
    usize::from(year % 4 == 0 && (year % 100 != 0 || year % 400 == 0))
}

/// A time type of a rule: tzcode's `struct ttinfo`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeType {
    /// The UT offset in seconds.
    pub utoff: i32,
    pub isdst: bool,
    /// The index of the abbreviation in `chars`.
    pub desigidx: i32,
    pub ttisstd: bool,
    pub ttisut: bool,
}

/// A time zone rule: tzcode's `struct state`, without leap seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub timecnt: i32,
    pub typecnt: i32,
    pub charcnt: i32,
    pub goback: bool,
    pub goahead: bool,
    /// The transition times, `MAX_TIMES` of them.
    pub ats: Vec<i64>,
    /// The time type after each transition, `MAX_TIMES` of them.
    pub types: Vec<u8>,
    /// `MAX_TYPES` time types.
    pub ttis: Vec<TimeType>,
    /// The abbreviations, each with a terminating zero: `CHARS_SIZE`
    /// bytes.
    pub chars: Vec<u8>,
    /// The time type before the first transition.
    pub defaulttype: i32,
}

/// A broken-down local time: the fields of tzcode's `struct tm` that the
/// time services give.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalTime {
    /// The year minus 1900.
    pub year: i64,
    /// 0 to 11.
    pub month: i64,
    /// 1 to 31.
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    /// 0 (Sunday) to 6.
    pub weekday: i64,
    /// 0 to 365.
    pub yearday: i64,
    pub isdst: bool,
    /// The abbreviation of the time type, such as "CEST".
    pub abbreviation: Vec<u8>,
    pub utoff: i32,
}

/// Why a rule cannot give a local time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TzError {
    /// The rule has counts or indices out of range: TimeZoneOutOfRange
    /// of the time services.
    OutOfRange,
    /// The local time is out of range: Overflow of the time services.
    Overflow,
}

impl Rule {
    /// A rule of zeros: what tzcode's tzloadbody starts from.
    fn empty() -> Rule {
        Rule {
            timecnt: 0,
            typecnt: 0,
            charcnt: 0,
            goback: false,
            goahead: false,
            ats: vec![0; MAX_TIMES],
            types: vec![0; MAX_TIMES],
            ttis: vec![TimeType::default(); MAX_TYPES],
            chars: vec![0; CHARS_SIZE],
            defaulttype: 0,
        }
    }

    /// The TimeZoneRule bytes of the rule in guest memory.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; RULE_SIZE];
        let mut put = |offset: usize, value: &[u8]| {
            bytes[offset..offset + value.len()].copy_from_slice(value);
        };
        put(0, &self.timecnt.to_le_bytes());
        put(4, &self.typecnt.to_le_bytes());
        put(8, &self.charcnt.to_le_bytes());
        put(0xc, &[u8::from(self.goback), u8::from(self.goahead)]);
        for (i, at) in self.ats.iter().enumerate() {
            put(ATS_OFFSET + 8 * i, &at.to_le_bytes());
        }
        put(TYPES_OFFSET, &self.types);
        for (i, tti) in self.ttis.iter().enumerate() {
            let offset = TTIS_OFFSET + TTINFO_SIZE * i;
            put(offset, &tti.utoff.to_le_bytes());
            put(offset + 4, &[u8::from(tti.isdst)]);
            put(offset + 8, &tti.desigidx.to_le_bytes());
            put(offset + 0xc, &[u8::from(tti.ttisstd), u8::from(tti.ttisut)]);
        }
        put(CHARS_OFFSET, &self.chars);
        put(DEFAULT_TYPE_OFFSET, &self.defaulttype.to_le_bytes());
        bytes
    }

    /// The rule of the TimeZoneRule `bytes`, which a guest gave. A bool
    /// is true if its byte is not zero.
    pub fn from_bytes(bytes: &[u8; RULE_SIZE]) -> Rule {
        let i32_at =
            |offset: usize| i32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let i64_at =
            |offset: usize| i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let ttis = (0..MAX_TYPES)
            .map(|i| {
                let offset = TTIS_OFFSET + TTINFO_SIZE * i;
                TimeType {
                    utoff: i32_at(offset),
                    isdst: bytes[offset + 4] != 0,
                    desigidx: i32_at(offset + 8),
                    ttisstd: bytes[offset + 0xc] != 0,
                    ttisut: bytes[offset + 0xd] != 0,
                }
            })
            .collect();
        Rule {
            timecnt: i32_at(0),
            typecnt: i32_at(4),
            charcnt: i32_at(8),
            goback: bytes[0xc] != 0,
            goahead: bytes[0xd] != 0,
            ats: (0..MAX_TIMES).map(|i| i64_at(ATS_OFFSET + 8 * i)).collect(),
            types: bytes[TYPES_OFFSET..TYPES_OFFSET + MAX_TIMES].to_vec(),
            ttis,
            chars: bytes[CHARS_OFFSET..CHARS_OFFSET + CHARS_SIZE].to_vec(),
            defaulttype: i32_at(DEFAULT_TYPE_OFFSET),
        }
    }

    /// The zero-terminated string at `index` of the chars.
    fn chars_at(&self, index: usize) -> &[u8] {
        let rest = &self.chars[index.min(CHARS_SIZE)..];
        let end = rest
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(rest.len());
        &rest[..end]
    }

    /// tzcode's typesequiv: the same offset, DST flag and abbreviation.
    fn types_equivalent(&self, a: usize, b: usize) -> bool {
        let typecnt = self.typecnt as usize;
        if a >= typecnt || b >= typecnt {
            return false;
        }
        let (x, y) = (self.ttis[a], self.ttis[b]);
        x.utoff == y.utoff
            && x.isdst == y.isdst
            && self.chars_at(x.desigidx as usize) == self.chars_at(y.desigidx as usize)
    }

    /// The checks of the time services before they use a rule (Eden,
    /// psc/time/time_zone.cpp, ValidateRule): the counts, the types of the
    /// transitions, and the abbreviation indices of the time types in use.
    /// Also what keeps the port in its arrays where tzcode would read
    /// outside them: counts that are not negative, and a default type
    /// with its abbreviation in range.
    fn validate(&self) -> Result<(), TzError> {
        let in_range = |count: i32, max: usize| (0..=max as i32).contains(&count);
        if !in_range(self.typecnt, MAX_TYPES)
            || !in_range(self.timecnt, MAX_TIMES)
            || !in_range(self.charcnt, MAX_CHARS)
            || !(0..MAX_TYPES as i32).contains(&self.defaulttype)
        {
            return Err(TzError::OutOfRange);
        }
        let typecnt = self.typecnt as usize;
        if self.types[..self.timecnt as usize]
            .iter()
            .any(|&t| usize::from(t) >= typecnt)
        {
            return Err(TzError::OutOfRange);
        }
        let default_type = &self.ttis[self.defaulttype as usize];
        if self.ttis[..typecnt]
            .iter()
            .chain([default_type])
            .any(|tti| !(0..CHARS_SIZE as i32).contains(&tti.desigidx))
        {
            return Err(TzError::OutOfRange);
        }
        Ok(())
    }

    /// The local time of the POSIX time `t` under the rule: tzcode's
    /// localsub.
    pub fn local_time(&self, t: i64) -> Result<LocalTime, TzError> {
        self.validate()?;
        self.local(t).ok_or(TzError::Overflow)
    }

    fn local(&self, t: i64) -> Option<LocalTime> {
        let timecnt = self.timecnt as usize;
        // tzcode reads ats[timecnt - 1] here; a rule with no transitions
        // has no times to repeat.
        if timecnt > 0
            && ((self.goback && t < self.ats[0]) || (self.goahead && t > self.ats[timecnt - 1]))
        {
            let (first, last) = (self.ats[0], self.ats[timecnt - 1]);
            let mut seconds = if t < first {
                first.checked_sub(t)?
            } else {
                t.checked_sub(last)?
            };
            seconds -= 1;
            let mut years = seconds / SECS_PER_REPEAT * YEARS_PER_REPEAT;
            seconds = years * AVG_SECS_PER_YEAR;
            years += YEARS_PER_REPEAT;
            let new_t = if t < first {
                t.checked_add(seconds)?.checked_add(SECS_PER_REPEAT)?
            } else {
                t.checked_sub(seconds)?.checked_sub(SECS_PER_REPEAT)?
            };
            if new_t < first || new_t > last {
                return None;
            }
            let mut result = self.local(new_t)?;
            let year = if t < first {
                result.year - years
            } else {
                result.year + years
            };
            if !(i32::MIN as i64..=i32::MAX as i64).contains(&year) {
                return None;
            }
            result.year = year;
            return Some(result);
        }
        let index = if timecnt == 0 || t < self.ats[0] {
            self.defaulttype as usize
        } else {
            let (mut lo, mut hi) = (1, timecnt);
            while lo < hi {
                let mid = (lo + hi) >> 1;
                if t < self.ats[mid] {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            usize::from(self.types[lo - 1])
        };
        let tti = self.ttis[index];
        let mut result = time_from_offset(t, i64::from(tti.utoff))?;
        result.isdst = tti.isdst;
        result.abbreviation = self.chars_at(tti.desigidx as usize).to_vec();
        result.utoff = tti.utoff;
        Some(result)
    }
}

/// tzcode's leaps_thru_end_of: the leap years from year 1 to `y`.
fn leaps_thru_end_of(y: i64) -> i64 {
    let nonneg = |y: i64| y / 4 - y / 100 + y / 400;
    if y < 0 {
        -1 - nonneg(-1 - y)
    } else {
        nonneg(y)
    }
}

/// tzcode's timesub without leap seconds: the broken-down time of `t` at
/// the UT offset `offset`.
fn time_from_offset(t: i64, offset: i64) -> Option<LocalTime> {
    let tdays = t / SECS_PER_DAY;
    let mut rem = t % SECS_PER_DAY;
    rem += offset % SECS_PER_DAY + 3 * SECS_PER_DAY;
    let dayoff = offset / SECS_PER_DAY + rem / SECS_PER_DAY - 3;
    rem %= SECS_PER_DAY;
    let mut dayrem = tdays % DAYS_PER_REPEAT;
    dayrem += dayoff % DAYS_PER_REPEAT;
    let mut y = EPOCH_YEAR - YEARS_PER_REPEAT
        + (1 + dayoff / DAYS_PER_REPEAT + dayrem / DAYS_PER_REPEAT
            - i64::from((dayrem % DAYS_PER_REPEAT) < 0)
            + tdays / DAYS_PER_REPEAT)
            * YEARS_PER_REPEAT;
    let mut idays = tdays % DAYS_PER_REPEAT;
    idays += dayoff % DAYS_PER_REPEAT + 2 * DAYS_PER_REPEAT;
    idays %= DAYS_PER_REPEAT;
    while YEAR_LENGTHS[is_leap(y)] <= idays {
        let tdelta = idays / DAYS_PER_LEAP_YEAR;
        let ydelta = tdelta + i64::from(tdelta == 0);
        let new_y = y + ydelta;
        let leapdays = leaps_thru_end_of(new_y - 1) - leaps_thru_end_of(y - 1);
        idays -= ydelta * DAYS_PER_NORMAL_YEAR;
        idays -= leapdays;
        y = new_y;
    }
    // tm_year is an int.
    let year = y - TM_YEAR_BASE;
    if !(i32::MIN as i64..=i32::MAX as i64).contains(&year) {
        return None;
    }
    let yearday = idays;
    let mut weekday = (TM_WDAY_BASE
        + (year % DAYS_PER_WEEK) * (DAYS_PER_NORMAL_YEAR % DAYS_PER_WEEK)
        + leaps_thru_end_of(y - 1)
        - leaps_thru_end_of(TM_YEAR_BASE - 1)
        + idays)
        % DAYS_PER_WEEK;
    if weekday < 0 {
        weekday += DAYS_PER_WEEK;
    }
    let hour = rem / SECS_PER_HOUR;
    rem %= SECS_PER_HOUR;
    let lengths = &MONTH_LENGTHS[is_leap(y)];
    let mut month = 0;
    while idays >= lengths[month] {
        idays -= lengths[month];
        month += 1;
    }
    Some(LocalTime {
        year,
        month: month as i64,
        day: idays + 1,
        hour,
        minute: rem / SECS_PER_MIN,
        second: rem % SECS_PER_MIN,
        weekday,
        yearday,
        isdst: false,
        abbreviation: Vec::new(),
        utoff: offset as i32,
    })
}

/// A reader of a zone file.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Option<&[u8]> {
        let bytes = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(bytes)
    }

    fn i32(&mut self) -> Option<i32> {
        self.take(4)
            .map(|bytes| i32::from_be_bytes(bytes.try_into().unwrap()))
    }

    fn i64(&mut self) -> Option<i64> {
        self.take(8)
            .map(|bytes| i64::from_be_bytes(bytes.try_into().unwrap()))
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }
}

/// The size of the header of a zone file (`struct tzhead`).
const HEADER_SIZE: usize = 44;

/// Parses the zone file `bytes`: tzcode's tzloadbody, with the TZ string
/// of a version 2 file to extend the transitions. A file with leap
/// seconds is an error, because a rule has no room for them; zic writes
/// them only with -L.
pub fn parse(bytes: &[u8]) -> Option<Rule> {
    let mut sp = Rule::empty();
    let mut rest = bytes;
    if rest.len() < HEADER_SIZE {
        return None;
    }
    for stored in [4, 8] {
        let mut data = Reader { bytes: rest, at: 0 };
        data.take(4)?;
        let version = data.u8()?;
        data.take(15)?;
        let mut count = || data.i32().map(i64::from);
        let (ttisutcnt, ttisstdcnt, leapcnt) = (count()?, count()?, count()?);
        let (timecnt, typecnt, charcnt) = (count()?, count()?, count()?);
        let below = |count: i64, max: usize| 0 <= count && count < max as i64;
        if !((0..MAX_LEAPS).contains(&leapcnt)
            && below(typecnt, MAX_TYPES)
            && below(timecnt, MAX_TIMES)
            && below(charcnt, MAX_CHARS)
            && below(ttisstdcnt, MAX_TYPES)
            && below(ttisutcnt, MAX_TYPES))
        {
            return None;
        }
        let datablock_size = (timecnt * stored
            + timecnt
            + typecnt * 6
            + charcnt
            + leapcnt * (stored + 4)
            + ttisstdcnt
            + ttisutcnt) as usize;
        if rest.len() < HEADER_SIZE + datablock_size {
            return None;
        }
        if stored == 4 && version != 0 {
            data.at += datablock_size;
        } else {
            if !((ttisstdcnt == typecnt || ttisstdcnt == 0)
                && (ttisutcnt == typecnt || ttisutcnt == 0))
                || leapcnt != 0
            {
                return None;
            }
            read_data(&mut sp, &mut data, stored, timecnt, typecnt, charcnt)?;
            // The standard/wall indicators, then the UT/local indicators.
            let types = typecnt as usize;
            for tti in &mut sp.ttis[..types] {
                tti.ttisstd = indicator(&mut data, ttisstdcnt)?;
            }
            for tti in &mut sp.ttis[..types] {
                tti.ttisut = indicator(&mut data, ttisutcnt)?;
            }
        }
        rest = &rest[data.at..];
        if version == 0 {
            break;
        }
    }
    if rest.len() > 2
        && rest[0] == b'\n'
        && rest[rest.len() - 1] == b'\n'
        && sp.typecnt as usize + 2 <= MAX_TYPES
    {
        // The TZ string, as a C string.
        let text = &rest[1..rest.len() - 1];
        let text = &text[..text
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(text.len())];
        if let Some(ts) = tz_string(text, &sp) {
            extend(&mut sp, ts);
        }
    }
    if sp.typecnt == 0 {
        return None;
    }
    set_repeats(&mut sp);
    sp.defaulttype = default_type(&sp);
    Some(sp)
}

/// The next indicator of a list of `count` indicators: false if the list
/// is empty, else a byte that is 0 or 1.
fn indicator(data: &mut Reader<'_>, count: i64) -> Option<bool> {
    if count == 0 {
        return Some(false);
    }
    match data.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Reads the transitions, their types, the time types and the
/// abbreviations of a data block into `sp`. A transition at the time of
/// the one before it takes its place.
fn read_data(
    sp: &mut Rule,
    data: &mut Reader<'_>,
    stored: i64,
    timecnt: i64,
    typecnt: i64,
    charcnt: i64,
) -> Option<()> {
    sp.typecnt = typecnt as i32;
    sp.charcnt = charcnt as i32;
    let mut kept = vec![true; timecnt as usize];
    let mut count = 0;
    for i in 0..timecnt as usize {
        let at = if stored == 4 {
            i64::from(data.i32()?)
        } else {
            data.i64()?
        };
        if count > 0 && at <= sp.ats[count - 1] {
            if at < sp.ats[count - 1] {
                return None;
            }
            kept[i - 1] = false;
            count -= 1;
        }
        sp.ats[count] = at;
        count += 1;
    }
    let mut types = 0;
    for keep in kept {
        let typ = data.u8()?;
        if i64::from(typ) >= typecnt {
            return None;
        }
        if keep {
            sp.types[types] = typ;
            types += 1;
        }
    }
    sp.timecnt = count as i32;
    for tti in &mut sp.ttis[..typecnt as usize] {
        tti.utoff = data.i32()?;
        tti.isdst = match data.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let desigidx = data.u8()?;
        if i64::from(desigidx) >= charcnt {
            return None;
        }
        tti.desigidx = i32::from(desigidx);
    }
    let charcnt = charcnt as usize;
    sp.chars[..charcnt].copy_from_slice(data.take(charcnt)?);
    sp.chars[charcnt..charcnt + CHARS_EXTRA].fill(0);
    Some(())
}

/// Adds the transitions of the rule `ts` of the TZ string after those of
/// `sp`, if its abbreviations fit, as tzloadbody does.
fn extend(sp: &mut Rule, mut ts: Rule) {
    // Reuse the abbreviations of sp: tzcode compares the C string at
    // each index of its chars.
    let mut gotabbr = 0;
    let mut charcnt = sp.charcnt as usize;
    for i in 0..ts.typecnt as usize {
        let abbreviation = ts.chars_at(ts.ttis[i].desigidx as usize).to_vec();
        let found = (0..charcnt).find(|&j| sp.chars_at(j) == abbreviation);
        match found {
            Some(j) => {
                ts.ttis[i].desigidx = j as i32;
                gotabbr += 1;
            }
            None => {
                let j = charcnt;
                if j + abbreviation.len() < MAX_CHARS {
                    sp.chars[j..j + abbreviation.len()].copy_from_slice(&abbreviation);
                    sp.chars[j + abbreviation.len()] = 0;
                    charcnt = j + abbreviation.len() + 1;
                    ts.ttis[i].desigidx = j as i32;
                    gotabbr += 1;
                }
            }
        }
    }
    if gotabbr != ts.typecnt {
        return;
    }
    sp.charcnt = charcnt as i32;
    // Trailing transitions that do not change the type do not help.
    while sp.timecnt > 1 && sp.types[sp.timecnt as usize - 1] == sp.types[sp.timecnt as usize - 2] {
        sp.timecnt -= 1;
    }
    for i in 0..ts.timecnt as usize {
        let count = sp.timecnt as usize;
        if count >= MAX_TIMES {
            break;
        }
        let t = ts.ats[i];
        if count > 0 && t <= sp.ats[count - 1] {
            continue;
        }
        sp.ats[count] = t;
        sp.types[count] = sp.typecnt as u8 + ts.types[i];
        sp.timecnt += 1;
    }
    for &tti in &ts.ttis[..ts.typecnt as usize] {
        sp.ttis[sp.typecnt as usize] = tti;
        sp.typecnt += 1;
    }
}

/// Sets goback and goahead if the transitions repeat after 400 years, as
/// tzloadbody does.
fn set_repeats(sp: &mut Rule) {
    let timecnt = sp.timecnt as usize;
    if timecnt <= 1 {
        return;
    }
    if let Some(repeat_at) = sp.ats[0].checked_add(SECS_PER_REPEAT) {
        let repeat_type = usize::from(sp.types[0]);
        sp.goback |= (1..timecnt).any(|i| {
            sp.ats[i] == repeat_at && sp.types_equivalent(usize::from(sp.types[i]), repeat_type)
        });
    }
    if let Some(repeat_at) = sp.ats[timecnt - 1].checked_sub(SECS_PER_REPEAT) {
        let repeat_type = usize::from(sp.types[timecnt - 1]);
        sp.goahead |= (0..timecnt - 1).rev().any(|i| {
            sp.ats[i] == repeat_at && sp.types_equivalent(usize::from(sp.types[i]), repeat_type)
        });
    }
}

/// The time type for times before the first transition, as tzloadbody
/// infers it.
fn default_type(sp: &Rule) -> i32 {
    let timecnt = sp.timecnt as usize;
    let unspecified = |i: usize| sp.chars_at(sp.ttis[i].desigidx as usize) == b"-00";
    // Type 0, if it does not specify local time or no transition uses it.
    let used = sp.types[..timecnt].contains(&0);
    if !(used && !unspecified(0)) {
        return 0;
    }
    // The standard type below the type of the first transition, if that
    // is DST.
    if timecnt > 0
        && sp.ttis[usize::from(sp.types[0])].isdst
        && let Some(i) = (0..usize::from(sp.types[0]))
            .rev()
            .find(|&i| !sp.ttis[i].isdst)
    {
        return i as i32;
    }
    // The first standard type, else type 0.
    (0..sp.typecnt as usize)
        .find(|&i| !sp.ttis[i].isdst)
        .unwrap_or(0) as i32
}

/// The byte at `index` of a C string: 0 past its end.
fn at(text: &[u8], index: usize) -> u8 {
    text.get(index).copied().unwrap_or(0)
}

/// The end of an abbreviation: tzcode's getzname.
fn abbreviation_end(text: &[u8], mut i: usize) -> usize {
    while !matches!(at(text, i), 0 | b'0'..=b'9' | b',' | b'-' | b'+') {
        i += 1;
    }
    i
}

/// The index of `delimiter`, or of the end: tzcode's getqzname.
fn quoted_end(text: &[u8], mut i: usize, delimiter: u8) -> usize {
    while at(text, i) != 0 && at(text, i) != delimiter {
        i += 1;
    }
    i
}

/// A number from `min` to `max`: tzcode's getnum.
fn number(text: &[u8], mut i: usize, min: i64, max: i64) -> Option<(usize, i64)> {
    if !at(text, i).is_ascii_digit() {
        return None;
    }
    let mut value = 0;
    while at(text, i).is_ascii_digit() {
        value = value * 10 + i64::from(at(text, i) - b'0');
        if value > max {
            return None;
        }
        i += 1;
    }
    (value >= min).then_some((i, value))
}

/// Seconds in hh[:mm[:ss]] form: tzcode's getsecs. The hours go to 167,
/// for rules such as "M10.4.6/26".
fn seconds(text: &[u8], i: usize) -> Option<(usize, i64)> {
    let (mut i, hours) = number(text, i, 0, HOURS_PER_DAY * DAYS_PER_WEEK - 1)?;
    let mut secs = hours * SECS_PER_HOUR;
    if at(text, i) == b':' {
        let (j, minutes) = number(text, i + 1, 0, MINS_PER_HOUR - 1)?;
        i = j;
        secs += minutes * SECS_PER_MIN;
        if at(text, i) == b':' {
            // 60 allows for leap seconds.
            let (j, extra) = number(text, i + 1, 0, SECS_PER_MIN)?;
            i = j;
            secs += extra;
        }
    }
    Some((i, secs))
}

/// An offset in [+-]hh[:mm[:ss]] form: tzcode's getoffset.
fn offset(text: &[u8], mut i: usize) -> Option<(usize, i64)> {
    let negative = at(text, i) == b'-';
    if matches!(at(text, i), b'-' | b'+') {
        i += 1;
    }
    let (i, secs) = seconds(text, i)?;
    Some((i, if negative { -secs } else { secs }))
}

/// A date of a TZ string rule.
#[derive(Clone, Copy)]
enum Date {
    /// Jn: day 1 to 365, without February 29.
    Julian(i64),
    /// n: day 0 to 365.
    DayOfYear(i64),
    /// Mm.n.d: day d of week n of month m.
    MonthWeekDay { month: i64, week: i64, day: i64 },
}

/// A date[/time] rule: tzcode's getrule. The time is 02:00 if the rule
/// has none.
fn transition_rule(text: &[u8], i: usize) -> Option<(usize, Date, i64)> {
    let (mut i, date) = match at(text, i) {
        b'J' => {
            let (i, day) = number(text, i + 1, 1, DAYS_PER_NORMAL_YEAR)?;
            (i, Date::Julian(day))
        }
        b'M' => {
            let (i, month) = number(text, i + 1, 1, MONS_PER_YEAR)?;
            if at(text, i) != b'.' {
                return None;
            }
            let (i, week) = number(text, i + 1, 1, 5)?;
            if at(text, i) != b'.' {
                return None;
            }
            let (i, day) = number(text, i + 1, 0, DAYS_PER_WEEK - 1)?;
            (i, Date::MonthWeekDay { month, week, day })
        }
        byte if byte.is_ascii_digit() => {
            let (i, day) = number(text, i, 0, DAYS_PER_LEAP_YEAR - 1)?;
            (i, Date::DayOfYear(day))
        }
        _ => return None,
    };
    let mut time = 2 * SECS_PER_HOUR;
    if at(text, i) == b'/' {
        (i, time) = offset(text, i + 1)?;
    }
    Some((i, date, time))
}

/// The time in `year`, from its start, when `date` at `time` in local
/// time comes, at the UT offset `utoff`: tzcode's transtime.
fn transition_time(year: i64, date: Date, time: i64, utoff: i64) -> i64 {
    let leap = is_leap(year);
    let value = match date {
        Date::Julian(day) => {
            let mut value = (day - 1) * SECS_PER_DAY;
            if leap == 1 && day >= 60 {
                value += SECS_PER_DAY;
            }
            value
        }
        Date::DayOfYear(day) => day * SECS_PER_DAY,
        Date::MonthWeekDay { month, week, day } => {
            // Zeller's congruence: the weekday of the first day of the
            // month.
            let m1 = (month + 9) % 12 + 1;
            let yy0 = if month <= 2 { year - 1 } else { year };
            let (yy1, yy2) = (yy0 / 100, yy0 % 100);
            let mut dow = ((26 * m1 - 2) / 10 + 1 + yy2 + yy2 / 4 + yy1 / 4 - 2 * yy1) % 7;
            if dow < 0 {
                dow += DAYS_PER_WEEK;
            }
            let mut d = day - dow;
            if d < 0 {
                d += DAYS_PER_WEEK;
            }
            let lengths = &MONTH_LENGTHS[leap];
            for _ in 1..week {
                if d + DAYS_PER_WEEK >= lengths[month as usize - 1] {
                    break;
                }
                d += DAYS_PER_WEEK;
            }
            d * SECS_PER_DAY + lengths[..month as usize - 1].iter().sum::<i64>() * SECS_PER_DAY
        }
    };
    value + time + utoff
}

/// The rule of the TZ string `text` of a zone file whose transitions are
/// in `base`: tzcode's tzparse with a base state. The rule has the
/// transitions from the last one of `base` for 400 years.
fn tz_string(text: &[u8], base: &Rule) -> Option<Rule> {
    let mut sp = Rule::empty();
    let name = |i: usize| -> Option<(usize, &[u8])> {
        if at(text, i) == b'<' {
            let end = quoted_end(text, i + 1, b'>');
            if at(text, end) != b'>' {
                return None;
            }
            Some((end + 1, &text[i + 1..end]))
        } else {
            let end = abbreviation_end(text, i);
            Some((end, &text[i..end]))
        }
    };
    let (i, std_name) = name(0)?;
    if std_name.is_empty() {
        return None;
    }
    let (mut i, std_offset) = offset(text, i)?;
    let mut charcnt = std_name.len() + 1;
    let atlo = match base.timecnt {
        0 => i64::MIN,
        count => base.ats[count as usize - 1],
    };
    let mut dst_name: &[u8] = &[];
    if at(text, i) == 0 {
        sp.typecnt = 1;
        sp.ttis[0] = time_type(-std_offset, false, 0);
    } else {
        (i, dst_name) = name(i)?;
        if dst_name.is_empty() {
            return None;
        }
        charcnt += dst_name.len() + 1;
        if CHARS_SIZE < charcnt {
            return None;
        }
        let dst_offset = if matches!(at(text, i), 0 | b',' | b';') {
            std_offset - SECS_PER_HOUR
        } else {
            let (j, value) = offset(text, i)?;
            i = j;
            value
        };
        // No rules: the default rules, as there is no posixrules file.
        let rules = if at(text, i) == 0 {
            DEFAULT_RULES
        } else {
            &text[i..]
        };
        if !matches!(at(rules, 0), b',' | b';') {
            return None;
        }
        let (j, start, start_time) = transition_rule(rules, 1)?;
        if at(rules, j) != b',' {
            return None;
        }
        let (j, end, end_time) = transition_rule(rules, j + 1)?;
        if at(rules, j) != 0 {
            return None;
        }
        sp.typecnt = 2;
        sp.ttis[0] = time_type(-std_offset, false, 0);
        sp.ttis[1] = time_type(-dst_offset, true, std_name.len() as i32 + 1);
        let years = Years {
            start: (start, start_time, std_offset),
            end: (end, end_time, dst_offset),
            atlo,
        };
        years.transitions(&mut sp);
    }
    if CHARS_SIZE < charcnt {
        return None;
    }
    sp.charcnt = charcnt as i32;
    sp.chars[..std_name.len()].copy_from_slice(std_name);
    let dst_start = std_name.len() + 1;
    sp.chars[dst_start..dst_start + dst_name.len()].copy_from_slice(dst_name);
    Some(sp)
}

fn time_type(utoff: i64, isdst: bool, desigidx: i32) -> TimeType {
    TimeType {
        utoff: utoff as i32,
        isdst,
        desigidx,
        ttisstd: false,
        ttisut: false,
    }
}

/// The two yearly transitions of a TZ string rule: each date, its local
/// time and the UT offset before it, and the time of the last
/// transition of the zone file.
struct Years {
    start: (Date, i64, i64),
    end: (Date, i64, i64),
    atlo: i64,
}

impl Years {
    /// The transitions from the year of `atlo`, as tzparse makes them.
    fn transitions(&self, sp: &mut Rule) {
        let mut janfirst: i64 = 0;
        let mut janoffset: i64 = 0;
        let mut yearbeg = EPOCH_YEAR;
        loop {
            let yearsecs = YEAR_LENGTHS[is_leap(yearbeg - 1)] * SECS_PER_DAY;
            yearbeg -= 1;
            match janfirst.checked_sub(yearsecs) {
                Some(value) => janfirst = value,
                None => {
                    janoffset = -yearsecs;
                    break;
                }
            }
            if !(self.atlo < janfirst && EPOCH_YEAR - YEARS_PER_REPEAT / 2 < yearbeg) {
                break;
            }
        }
        loop {
            let yearsecs = YEAR_LENGTHS[is_leap(yearbeg)] * SECS_PER_DAY;
            let Some(janfirst1) = janfirst.checked_add(yearsecs) else {
                break;
            };
            if yearbeg + 1 > i64::from(i32::MAX) || self.atlo <= janfirst1 {
                break;
            }
            yearbeg += 1;
            janfirst = janfirst1;
        }
        let yearlim = (yearbeg + YEARS_PER_REPEAT + 1).min(i64::from(i32::MAX));
        let mut timecnt = 0;
        let mut year = yearbeg;
        while year < yearlim {
            let (date, time, utoff) = self.start;
            let mut starttime = transition_time(year, date, time, utoff);
            let (date, time, utoff) = self.end;
            let mut endtime = transition_time(year, date, time, utoff);
            let yearsecs = YEAR_LENGTHS[is_leap(year)] * SECS_PER_DAY;
            let reversed = endtime < starttime;
            if reversed {
                std::mem::swap(&mut starttime, &mut endtime);
            }
            if reversed || (starttime < endtime && endtime - starttime < yearsecs) {
                if MAX_TIMES - 2 < timecnt {
                    break;
                }
                for (when, typ) in [(starttime, !reversed), (endtime, reversed)] {
                    if let Some(at) = janfirst.checked_add(janoffset + when)
                        && self.atlo <= at
                    {
                        sp.ats[timecnt] = at;
                        sp.types[timecnt] = u8::from(typ);
                        timecnt += 1;
                    }
                }
            }
            match janfirst.checked_add(janoffset + yearsecs) {
                Some(value) => janfirst = value,
                None => break,
            }
            janoffset = 0;
            year += 1;
        }
        sp.timecnt = timecnt as i32;
        if timecnt == 0 {
            // Perpetual DST.
            sp.ttis[0] = sp.ttis[1];
            sp.typecnt = 1;
        } else if YEARS_PER_REPEAT < year - yearbeg {
            sp.goback = true;
            sp.goahead = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tzdata;

    fn rule(zone: &str) -> Rule {
        parse(tzdata::zone(zone).unwrap()).unwrap()
    }

    /// The local time as text: date, time, abbreviation, UT offset,
    /// weekday and day of the year.
    fn text(time: &LocalTime) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {} {} wday={} yday={}",
            time.year + 1900,
            time.month + 1,
            time.day,
            time.hour,
            time.minute,
            time.second,
            String::from_utf8_lossy(&time.abbreviation),
            time.utoff,
            time.weekday,
            time.yearday
        )
    }

    fn local(zone: &str, t: i64) -> String {
        text(&rule(zone).local_time(t).unwrap())
    }

    /// The expected times are those of the date command of macOS 27.2
    /// (`TZ=zone date -r t`), which uses its own copy of tzdata.
    #[test]
    fn local_times_match_the_date_command() {
        let cases = [
            // DST, and standard time on another day of the year.
            (
                "Europe/Berlin",
                1_719_835_200,
                "2024-07-01 14:00:00 CEST 7200 wday=1 yday=182",
            ),
            (
                "America/New_York",
                1_704_067_200,
                "2023-12-31 19:00:00 EST -18000 wday=0 yday=364",
            ),
            // The second before and the second of the start of DST.
            (
                "Europe/Berlin",
                1_711_846_799,
                "2024-03-31 01:59:59 CET 3600 wday=0 yday=90",
            ),
            (
                "Europe/Berlin",
                1_711_846_800,
                "2024-03-31 03:00:00 CEST 7200 wday=0 yday=90",
            ),
            // Before the first transition: local mean time, the default
            // type.
            (
                "Europe/Berlin",
                -5_364_662_400,
                "1800-01-01 00:53:28 LMT 3208 wday=3 yday=0",
            ),
            // Half-hour offsets, and an abbreviation that is a number.
            (
                "Australia/Lord_Howe",
                1_704_067_200,
                "2024-01-01 11:00:00 +11 39600 wday=1 yday=0",
            ),
            (
                "Asia/Kolkata",
                1_704_067_200,
                "2024-01-01 05:30:00 IST 19800 wday=1 yday=0",
            ),
            (
                "America/Sao_Paulo",
                1_704_067_200,
                "2023-12-31 21:00:00 -03 -10800 wday=0 yday=364",
            ),
            ("UTC", 0, "1970-01-01 00:00:00 UTC 0 wday=4 yday=0"),
            (
                "UTC",
                -2_208_988_800,
                "1900-01-01 00:00:00 UTC 0 wday=1 yday=0",
            ),
            // After the transitions of the file: the TZ string, then the
            // 400-year repeat.
            (
                "America/New_York",
                7_274_059_200,
                "2200-07-04 08:00:00 EDT -14400 wday=5 yday=184",
            ),
            (
                "America/New_York",
                19_896_840_000,
                "2600-07-04 08:00:00 EDT -14400 wday=5 yday=184",
            ),
        ];
        for (zone, t, expected) in cases {
            assert_eq!(local(zone, t), expected, "{zone} at {t}");
        }
        let time = rule("Europe/Berlin").local_time(1_719_835_200).unwrap();
        assert!(time.isdst);
    }

    #[test]
    fn each_zone_parses_and_gives_a_local_time() {
        for (name, bytes) in tzdata::ZONES {
            let rule = parse(bytes).unwrap_or_else(|| panic!("{name} does not parse"));
            assert!(rule.timecnt as usize <= MAX_TIMES, "{name}");
            assert!(rule.charcnt as usize <= MAX_CHARS, "{name}");
            for t in [i64::from(i32::MIN), 0, 1_767_225_600, 10_000_000_000] {
                rule.local_time(t)
                    .unwrap_or_else(|error| panic!("{name} at {t}: {error:?}"));
            }
        }
    }

    /// The TZ string of a file extends its transitions: New York has the
    /// DST of the string after 2037, and the times repeat after 400 years.
    #[test]
    fn the_tz_string_extends_the_transitions() {
        let rule = rule("America/New_York");
        assert!(rule.goahead);
        let last = rule.ats[rule.timecnt as usize - 1];
        assert!(last > 7_258_118_400, "the last transition is at {last}");
        let abbreviations = [b"EST".as_slice(), b"EDT"];
        let types = &rule.types[..rule.timecnt as usize];
        let last_type = rule.ttis[usize::from(types[types.len() - 1])];
        assert!(abbreviations.contains(&rule.chars_at(last_type.desigidx as usize)));
    }

    fn no_transitions() -> Rule {
        Rule::empty()
    }

    #[test]
    fn tz_strings_give_their_types_and_transitions() {
        let rule = tz_string(b"CET-1CEST,M3.5.0,M10.5.0/3", &no_transitions()).unwrap();
        assert_eq!((rule.typecnt, rule.charcnt), (2, 9));
        assert_eq!(&rule.chars[..9], b"CET\0CEST\0");
        assert_eq!(rule.ttis[0], time_type(3600, false, 0));
        assert_eq!(rule.ttis[1], time_type(7200, true, 4));
        // Two transitions a year for 401 years, from 200 years before
        // 1970, and the times repeat after 400 years.
        assert_eq!(rule.timecnt, 802);
        assert!(rule.goback && rule.goahead);
        let time = rule.local_time(1_719_835_200).unwrap();
        assert_eq!(text(&time), "2024-07-01 14:00:00 CEST 7200 wday=1 yday=182");
        // A quoted name, and no DST.
        let rule = tz_string(b"<+0330>-3:30", &no_transitions()).unwrap();
        assert_eq!((rule.typecnt, rule.timecnt), (1, 0));
        assert_eq!(&rule.chars[..6], b"+0330\0");
        assert_eq!(rule.ttis[0].utoff, 12600);
        // A DST name without rules gets the default rules: DST from the
        // second Sunday of March to the first Sunday of November.
        let rule = tz_string(b"EST5EDT", &no_transitions()).unwrap();
        let time = rule.local_time(1_719_835_200).unwrap();
        assert_eq!(
            text(&time),
            "2024-07-01 08:00:00 EDT -14400 wday=1 yday=182"
        );
        for bad in [
            b"".as_slice(),
            b"CET",
            b"CET-1CEST,M3.5.0",
            b"CET-1CEST,M13.5.0,M10.5.0",
            b"CET-1CEST;J0,J365",
            b"<CET-1",
            b"CET-168",
        ] {
            let text = String::from_utf8_lossy(bad);
            assert!(tz_string(bad, &no_transitions()).is_none(), "{text}");
        }
    }

    /// The bytes of a rule have the C layout of the TimeZoneRule.
    #[test]
    fn a_rule_has_the_layout_of_a_time_zone_rule() {
        let rule = rule("Europe/Berlin");
        let bytes = rule.to_bytes();
        assert_eq!(bytes.len(), 0x4000);
        assert_eq!(bytes[0..4], rule.timecnt.to_le_bytes());
        assert_eq!(bytes[4..8], rule.typecnt.to_le_bytes());
        assert_eq!(bytes[8..0xc], rule.charcnt.to_le_bytes());
        assert_eq!(bytes[0x10..0x18], rule.ats[0].to_le_bytes());
        assert_eq!(bytes[0x1f50], rule.types[0]);
        assert_eq!(bytes[0x2338..0x233c], rule.ttis[0].utoff.to_le_bytes());
        assert_eq!(bytes[0x2b38..0x2b3b], *b"LMT");
        assert_eq!(bytes[0x2d38..0x2d3c], rule.defaulttype.to_le_bytes());
        assert!(bytes[0x2d3c..].iter().all(|&byte| byte == 0));
        assert_eq!(Rule::from_bytes(&bytes.try_into().unwrap()), rule);
    }

    /// A rule from a guest has its counts and indices checked first.
    #[test]
    fn a_rule_out_of_range_gives_an_error() {
        let good = rule("Europe/Berlin");
        let mut bad = good.clone();
        bad.typecnt = 129;
        assert_eq!(bad.local_time(0), Err(TzError::OutOfRange));
        let mut bad = good.clone();
        bad.types[0] = bad.typecnt as u8;
        assert_eq!(bad.local_time(0), Err(TzError::OutOfRange));
        let mut bad = good.clone();
        bad.ttis[3].desigidx = 512;
        assert_eq!(bad.local_time(0), Err(TzError::OutOfRange));
        let mut bad = good.clone();
        bad.timecnt = -1;
        assert_eq!(bad.local_time(0), Err(TzError::OutOfRange));
        let mut bad = good;
        bad.defaulttype = 128;
        assert_eq!(bad.local_time(0), Err(TzError::OutOfRange));
        // A year past the range of an int.
        assert_eq!(rule("UTC").local_time(i64::MAX), Err(TzError::Overflow));
    }

    /// The offset of the version 2 header of the zone file `file`, after
    /// the version 1 header and data block.
    fn second_header(file: &[u8]) -> usize {
        let count =
            |offset: usize| u32::from_be_bytes(file[offset..offset + 4].try_into().unwrap());
        let [ut, std, leap, time, types, chars] = [20, 24, 28, 32, 36, 40].map(count);
        44 + (time * 5 + types * 6 + chars + leap * 8 + std + ut) as usize
    }

    /// The indicators of the file are in the time types: two lists of
    /// `typecnt` bytes at the end of the version 2 data.
    #[test]
    fn the_indicators_of_the_file_are_in_the_time_types() {
        let file = tzdata::zone("Europe/Berlin").unwrap();
        let rule = rule("Europe/Berlin");
        let header = second_header(file);
        let count = |offset: usize| {
            u32::from_be_bytes(file[offset..offset + 4].try_into().unwrap()) as usize
        };
        let [ut, std, time, types, chars] =
            [20, 24, 32, 36, 40].map(|offset| count(header + offset));
        assert_eq!((ut, std), (types, types));
        let std_flags = header + 44 + time * 9 + types * 6 + chars;
        let ut_flags = std_flags + types;
        for i in 0..types {
            assert_eq!(rule.ttis[i].ttisstd, file[std_flags + i] == 1, "type {i}");
            assert_eq!(rule.ttis[i].ttisut, file[ut_flags + i] == 1, "type {i}");
        }
        // Berlin has types with only one of them.
        assert!((0..types).any(|i| rule.ttis[i].ttisstd != rule.ttis[i].ttisut));
    }

    /// Eden checks only the time types in use; a time type past them can
    /// have any bytes, unless it is the default type.
    #[test]
    fn only_the_time_types_in_use_are_checked() {
        let mut rule = rule("UTC");
        let unused = rule.typecnt as usize + 1;
        rule.ttis[unused].desigidx = -1;
        assert!(rule.local_time(0).is_ok());
        rule.defaulttype = unused as i32;
        assert_eq!(rule.local_time(0), Err(TzError::OutOfRange));
    }

    #[test]
    fn a_damaged_zone_file_does_not_parse() {
        let file = tzdata::zone("Europe/Berlin").unwrap();
        assert!(parse(file).is_some());
        assert!(parse(&file[..43]).is_none());
        assert!(parse(&file[..file.len() / 2]).is_none());
        let header = second_header(file);
        assert_eq!(file[header..header + 5], *b"TZif2");
        // A leap second count in the version 2 header.
        let mut leaps = file.to_vec();
        leaps[header + 31] = 1;
        assert!(parse(&leaps).is_none());
        // Type 200 after the first transition of the version 2 data.
        let mut types = file.to_vec();
        let count =
            |offset: usize| u32::from_be_bytes(file[offset..offset + 4].try_into().unwrap());
        let timecnt = count(header + 32) as usize;
        types[header + 44 + 8 * timecnt] = 200;
        assert!(parse(&types).is_none());
    }
}

//! Time zones: an IANA zone's rules, read from the zone database as `TZif`
//! files (RFC 8536) hold them, with the POSIX TZ rule a file ends with for
//! times past its last transition; or a fixed offset from UTC, for a zone
//! the database doesn't have.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hotseat_proto::{is_time_zone_name, is_time_zone_offset};

use crate::calendar::{civil_from_days, days_from_civil};

/// Where the image keeps the zone database, one `TZif` file per zone name.
pub const ZONE_DATABASE: &str = "/usr/share/zoneinfo";

/// The system's zone, as a `TZif` file or a link into the database.
pub const LOCALTIME: &str = "/etc/localtime";

/// The Seat's current `TZ` string inside `XDG_RUNTIME_DIR`, rewritten
/// atomically whenever the Seat's zone changes so already-open built-in
/// apps pick up updates on their next draw or refresh.
pub const RUNTIME_TIME_ZONE: &str = "time_zone";

/// The largest zone file read: the largest zone's is under 4 KiB.
const MAX_ZONE_FILE_BYTES: u64 = 256 * 1024;

const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i32 = 3600;

/// A zone, by its rules: the offset from UTC at any time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TimeZone {
    /// Its IANA name, when it is a zone of the database.
    name: Option<String>,
    rules: Rules,
}

impl TimeZone {
    /// The zone `name` from the image's zone database, or a fixed offset of
    /// `offset_minutes` east of UTC, or UTC, when the database has no zone
    /// of that name.
    #[must_use]
    pub fn load(name: &str, offset_minutes: Option<i16>) -> Self {
        Self::load_from(Path::new(ZONE_DATABASE), name, offset_minutes)
    }

    /// [`TimeZone::load`] from the zone database at `database`.
    fn load_from(database: &Path, name: &str, offset_minutes: Option<i16>) -> Self {
        if is_time_zone_name(name)
            && let Some(rules) = read_rules(&database.join(name))
        {
            return Self {
                name: Some(name.to_owned()),
                rules,
            };
        }
        let minutes = offset_minutes.filter(|minutes| is_time_zone_offset(*minutes));
        Self {
            name: None,
            rules: Rules::Fixed(minutes.map_or(0, |minutes| i32::from(minutes) * 60)),
        }
    }

    /// This process's zone, refreshed whenever the Seat's runtime zone file
    /// or [`LOCALTIME`] changes, cached in between.
    #[must_use]
    pub fn local() -> Arc<Self> {
        static CACHE: Mutex<Option<LocalCache>> = Mutex::new(None);
        let runtime = runtime_time_zone_path();
        let stamp = (
            runtime.as_deref().and_then(file_stamp),
            file_stamp(Path::new(LOCALTIME)),
        );
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.as_ref()
            && cached.stamp == stamp
        {
            return Arc::clone(&cached.zone);
        }
        let zone = Arc::new(Self::read_local_from(
            runtime.as_deref(),
            Path::new(ZONE_DATABASE),
            Path::new(LOCALTIME),
        ));
        *cache = Some(LocalCache {
            stamp,
            zone: Arc::clone(&zone),
        });
        zone
    }

    /// The zone in `XDG_RUNTIME_DIR/time_zone`, else `TZ`, else
    /// [`LOCALTIME`], else UTC.
    #[must_use]
    pub fn read_local() -> Self {
        let runtime = runtime_time_zone_path();
        Self::read_local_from(
            runtime.as_deref(),
            Path::new(ZONE_DATABASE),
            Path::new(LOCALTIME),
        )
    }

    fn read_local_from(runtime: Option<&Path>, database: &Path, localtime: &Path) -> Self {
        if let Some(path) = runtime
            && let Ok(text) = std::fs::read_to_string(path)
            && let Some(zone) = Self::parse_env_from(database, text.trim())
        {
            return zone;
        }
        if let Some(value) = std::env::var_os("TZ")
            .as_deref()
            .and_then(OsStr::to_str)
            .and_then(|tz| Self::parse_env_from(database, tz))
        {
            return value;
        }
        let name = std::fs::canonicalize(localtime)
            .or_else(|_| std::fs::read_link(localtime))
            .ok()
            .and_then(|link| {
                let (_, name) = link.to_str()?.rsplit_once("zoneinfo/")?;
                is_time_zone_name(name).then(|| name.to_owned())
            });
        read_rules(localtime).map_or_else(Self::default, |rules| Self { name, rules })
    }

    /// Reads a `TZ` value: an IANA zone in `database`, or a POSIX TZ rule
    /// such as `UTC-5:30`.
    fn parse_env_from(database: &Path, value: &str) -> Option<Self> {
        let trimmed = value.strip_prefix(':').unwrap_or(value).trim();
        if trimmed.is_empty() {
            return None;
        }
        if is_time_zone_name(trimmed)
            && let Some(rules) = read_rules(&database.join(trimmed))
        {
            return Some(Self {
                name: Some(trimmed.to_owned()),
                rules,
            });
        }
        Posix::parse(trimmed).map(|posix| Self {
            name: None,
            rules: if posix.dst.is_some() {
                Rules::Zone {
                    before: posix.standard,
                    transitions: Vec::new(),
                    after: Some(posix),
                }
            } else {
                Rules::Fixed(posix.standard)
            },
        })
    }

    /// A `TZ` value that represents this zone for child processes and
    /// built-in apps: its IANA name when from the database, else a POSIX
    /// fixed-offset rule such as `UTC-5:30` or `UTC+5`.
    #[must_use]
    pub fn env_value(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        format_posix_offset(self.rules.offset_at(0))
    }

    /// A minimal RFC 8536 `TZif` v2 file encoding this zone's fixed offset
    /// when it has no named entry in the zone database.
    #[must_use]
    pub fn fixed_tzif(&self) -> Vec<u8> {
        let footer = format_posix_offset(self.rules.offset_at(0));
        let mut out = Vec::with_capacity(44 + 44 + 6 + 2 + footer.len());
        // Minimal v1 header (0 transitions, 1 ttinfo, 1 char) + v1 data.
        out.extend_from_slice(&encode_tzif_header(b'2', 0, 1, 1));
        out.extend_from_slice(&self.rules.offset_at(0).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0]);
        // v2 header + v2 data + POSIX footer.
        out.extend_from_slice(&encode_tzif_header(b'2', 0, 1, 1));
        out.extend_from_slice(&self.rules.offset_at(0).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0]);
        out.push(b'\n');
        out.extend_from_slice(footer.as_bytes());
        out.push(b'\n');
        out
    }

    /// Its IANA name, when it is a zone of the database.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Its offset from UTC at `seconds` after 1970 began, in seconds east.
    #[must_use]
    pub fn offset_at(&self, seconds: i64) -> i32 {
        self.rules.offset_at(seconds)
    }

    /// `time` on this zone's clocks, as the time whose UTC date and time
    /// are those, for [`crate::calendar`] to read.
    #[must_use]
    pub fn wall_time(&self, time: SystemTime) -> SystemTime {
        let seconds = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
            Err(before) => {
                let d = before.duration();
                let secs = d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0));
                i64::try_from(secs).map_or(i64::MIN, |s| -s)
            }
        };
        let offset = self.offset_at(seconds);
        let by = Duration::from_secs(u64::from(offset.unsigned_abs()));
        if offset >= 0 {
            time.checked_add(by)
        } else {
            time.checked_sub(by)
        }
        .unwrap_or(time)
    }

    /// `seconds` after 1970 began, on this zone's clocks.
    #[must_use]
    pub fn wall_seconds(&self, seconds: i64) -> i64 {
        seconds.saturating_add(i64::from(self.offset_at(seconds)))
    }
}

/// Metadata fingerprint of a zone file for live cache invalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

struct LocalCache {
    stamp: (Option<FileStamp>, Option<FileStamp>),
    zone: Arc<TimeZone>,
}

fn runtime_time_zone_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    (!dir.is_empty()).then(|| PathBuf::from(dir).join(RUNTIME_TIME_ZONE))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta: Metadata = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

/// Formats `seconds` east of UTC as a POSIX fixed-offset `TZ` value.
fn format_posix_offset(seconds: i32) -> String {
    if seconds == 0 {
        return "UTC0".to_owned();
    }
    // POSIX TZ signs are inverted: east of UTC is negative.
    let sign = if seconds > 0 { '-' } else { '+' };
    let abs = seconds.unsigned_abs();
    let hours = abs / 3600;
    let minutes = (abs % 3600) / 60;
    let secs = abs % 60;
    if secs != 0 {
        format!("UTC{sign}{hours}:{minutes:02}:{secs:02}")
    } else if minutes != 0 {
        format!("UTC{sign}{hours}:{minutes:02}")
    } else {
        format!("UTC{sign}{hours}")
    }
}

fn encode_tzif_header(version: u8, transitions: u32, types: u32, chars: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[..4].copy_from_slice(b"TZif");
    header[4] = version;
    header[32..36].copy_from_slice(&transitions.to_be_bytes());
    header[36..40].copy_from_slice(&types.to_be_bytes());
    header[40..44].copy_from_slice(&chars.to_be_bytes());
    header
}

/// A zone's offsets over time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rules {
    /// One offset, in seconds east of UTC, always.
    Fixed(i32),
    /// A `TZif` file's.
    Zone {
        /// The offset before the first transition.
        before: i32,
        /// When the offset changed, in seconds after 1970 began, and to
        /// what, in order.
        transitions: Vec<(i64, i32)>,
        /// The rule after the last transition, if the file has one.
        after: Option<Posix>,
    },
}

impl Default for Rules {
    fn default() -> Self {
        Self::Fixed(0)
    }
}

impl Rules {
    fn offset_at(&self, seconds: i64) -> i32 {
        match self {
            Self::Fixed(offset) => *offset,
            Self::Zone {
                before,
                transitions,
                after,
            } => {
                let passed = transitions.partition_point(|&(at, _)| at <= seconds);
                if passed == transitions.len()
                    && let Some(rule) = after
                {
                    return rule.offset_at(seconds);
                }
                passed
                    .checked_sub(1)
                    .and_then(|last| transitions.get(last))
                    .map_or(*before, |&(_, offset)| offset)
            }
        }
    }
}

/// Reads the `TZif` file at `path`, as much of it as a zone file can be.
fn read_rules(path: &Path) -> Option<Rules> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_ZONE_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    parse_tzif(&bytes)
}

/// A `TZif` header's counts, in its order.
#[derive(Debug, Clone, Copy)]
struct Counts {
    is_ut: usize,
    is_std: usize,
    leap: usize,
    time: usize,
    types: usize,
    chars: usize,
}

const TZIF_HEADER_LEN: usize = 44;

/// A `TZif` file's header at the start of `bytes`: its version byte and
/// counts.
fn tzif_header(bytes: &[u8]) -> Option<(u8, Counts)> {
    let header = bytes.get(..TZIF_HEADER_LEN)?;
    if !header.starts_with(b"TZif") {
        return None;
    }
    let count = |index: usize| {
        let at = 20 + 4 * index;
        let word = header.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(word)).ok()
    };
    let counts = Counts {
        is_ut: count(0)?,
        is_std: count(1)?,
        leap: count(2)?,
        time: count(3)?,
        types: count(4)?,
        chars: count(5)?,
    };
    Some((header[4], counts))
}

/// The length of a data block of `counts` with `time_len`-byte times.
fn block_len(counts: Counts, time_len: usize) -> Option<usize> {
    let parts = [
        counts.time.checked_mul(time_len + 1)?,
        counts.types.checked_mul(6)?,
        counts.chars,
        counts.leap.checked_mul(time_len + 4)?,
        counts.is_std,
        counts.is_ut,
    ];
    parts.into_iter().try_fold(0_usize, usize::checked_add)
}

/// A zone's rules from a `TZif` file of version 1 to 4: from its 64-bit
/// block and footer when it has them, else from its 32-bit block.
fn parse_tzif(bytes: &[u8]) -> Option<Rules> {
    let (version, counts) = tzif_header(bytes)?;
    let v1 = bytes.get(TZIF_HEADER_LEN..)?;
    if version == 0 {
        return parse_block(v1, counts, 4).map(|((before, transitions), _)| Rules::Zone {
            before,
            transitions,
            after: None,
        });
    }
    let v2 = v1.get(block_len(counts, 4)?..)?;
    let (_, counts) = tzif_header(v2)?;
    let ((before, transitions), rest) = parse_block(v2.get(TZIF_HEADER_LEN..)?, counts, 8)?;
    // The footer: a POSIX TZ rule between newlines, empty for none.
    let after = rest
        .strip_prefix(b"\n")
        .and_then(|footer| footer.split(|byte| *byte == b'\n').next())
        .and_then(|footer| std::str::from_utf8(footer).ok())
        .and_then(Posix::parse);
    Some(Rules::Zone {
        before,
        transitions,
        after,
    })
}

/// A data block's offset before its first transition, and its transitions.
type Block = (i32, Vec<(i64, i32)>);

/// A data block, and the bytes after it.
fn parse_block(bytes: &[u8], counts: Counts, time_len: usize) -> Option<(Block, &[u8])> {
    let (block, rest) = bytes.split_at_checked(block_len(counts, time_len)?)?;
    let (times, block) = block.split_at_checked(counts.time * time_len)?;
    let (indexes, block) = block.split_at_checked(counts.time)?;
    let (types, _) = block.split_at_checked(counts.types * 6)?;
    let offsets: Vec<i32> = types
        .as_chunks::<6>()
        .0
        .iter()
        .map(|&[a, b, c, d, ..]| i32::from_be_bytes([a, b, c, d]))
        .collect();
    // RFC 8536 refuses -2^31, whose negation overflows.
    if offsets.is_empty() || offsets.contains(&i32::MIN) {
        return None;
    }
    let transitions = times
        .chunks_exact(time_len)
        .zip(indexes)
        .map(|(time, &index)| {
            let at = match time_len {
                4 => i64::from(i32::from_be_bytes(time.try_into().ok()?)),
                _ => i64::from_be_bytes(time.try_into().ok()?),
            };
            Some((at, *offsets.get(usize::from(index))?))
        })
        .collect::<Option<_>>()?;
    Some(((*offsets.first()?, transitions), rest))
}

/// A POSIX TZ rule: standard time, and the daylight saving time between
/// two days of each year, if the zone has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Posix {
    /// Standard time's offset, in seconds east of UTC.
    standard: i32,
    dst: Option<Dst>,
}

/// When a zone keeps daylight saving time, and its offset then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dst {
    /// Its offset, in seconds east of UTC.
    offset: i32,
    /// When it starts, in standard time.
    start: Change,
    /// When it ends, in daylight saving time.
    end: Change,
}

/// A day of a year and a time on it, local, in seconds from midnight: it
/// may be negative or past a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    day: Day,
    time: i32,
}

/// A day of a year, as POSIX TZ rules name one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Day {
    /// `Jn`: from 1 to 365, never counting 29 February.
    Julian(i64),
    /// `n`: from 0 to 365, counting 29 February.
    Ordinal(i64),
    /// `Mm.w.d`: weekday `d`, from 0 for Sunday, of week `w` of month `m`;
    /// week 5 is the month's last such weekday.
    Month { month: i64, week: i64, weekday: i64 },
}

impl Posix {
    /// A rule such as `CET-1CEST,M3.5.0,M10.5.0/3` or `<+0530>-5:30`;
    /// `None` for anything else, a zone with daylight saving time but no
    /// rule for it among them.
    fn parse(text: &str) -> Option<Self> {
        let mut rule = Cursor(text.as_bytes());
        rule.name()?;
        // POSIX offsets count hours west of UTC.
        let standard = -rule.hours(24)?;
        if rule.0.is_empty() {
            return Some(Self {
                standard,
                dst: None,
            });
        }
        rule.name()?;
        let offset = if rule.0.first() == Some(&b',') {
            standard + SECONDS_PER_HOUR
        } else {
            -rule.hours(24)?
        };
        rule.expect(b',')?;
        let start = rule.change()?;
        rule.expect(b',')?;
        let end = rule.change()?;
        rule.0.is_empty().then_some(Self {
            standard,
            dst: Some(Dst { offset, start, end }),
        })
    }

    fn offset_at(&self, seconds: i64) -> i32 {
        let Some(dst) = self.dst else {
            return self.standard;
        };
        let local = seconds.saturating_add(i64::from(self.standard));
        let (year, _, _) = civil_from_days(local.div_euclid(SECONDS_PER_DAY));
        // RFC 8536 allows transition times up to +-167 hours from the day's
        // midnight, so a change for an adjacent year can cross New Year's.
        let mut transitions = [
            (dst.start.at(year - 1, self.standard), true),
            (dst.end.at(year - 1, dst.offset), false),
            (dst.start.at(year, self.standard), true),
            (dst.end.at(year, dst.offset), false),
            (dst.start.at(year + 1, self.standard), true),
            (dst.end.at(year + 1, dst.offset), false),
        ];
        // On a tie (e.g. all-year DST `0/0,J365/25`), start sorts after end
        // so the instant belongs to DST.
        transitions.sort_unstable();
        let in_dst = transitions
            .iter()
            .rfind(|&&(at, _)| at <= seconds)
            .is_some_and(|&(_, is_start)| is_start);
        if in_dst { dst.offset } else { self.standard }
    }
}

impl Change {
    /// When it happens in `year`, in seconds after 1970 began, on clocks
    /// `offset` seconds east of UTC.
    fn at(self, year: i64, offset: i32) -> i64 {
        let day = self.day.days(year);
        day.saturating_mul(SECONDS_PER_DAY)
            .saturating_add(i64::from(self.time))
            .saturating_sub(i64::from(offset))
    }
}

impl Day {
    /// The day in `year`, counted from 1 January 1970.
    fn days(self, year: i64) -> i64 {
        let new_year = days_from_civil(year, 1, 1);
        match self {
            Self::Julian(day) => {
                let leap = days_from_civil(year, 3, 1) - days_from_civil(year, 2, 28) == 2;
                new_year + day - 1 + i64::from(leap && day >= 60)
            }
            Self::Ordinal(day) => new_year + day,
            Self::Month {
                month,
                week,
                weekday,
            } => {
                let first = days_from_civil(year, month, 1);
                let next_month = if month == 12 {
                    days_from_civil(year + 1, 1, 1)
                } else {
                    days_from_civil(year, month + 1, 1)
                };
                // 1 January 1970 was a Thursday, weekday 4.
                let first_weekday = (first + 4).rem_euclid(7);
                let mut day = first + (weekday - first_weekday).rem_euclid(7) + 7 * (week - 1);
                while day >= next_month {
                    day -= 7;
                }
                day
            }
        }
    }
}

/// What is left of a POSIX TZ rule to read.
struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn expect(&mut self, byte: u8) -> Option<()> {
        let (&first, rest) = self.0.split_first()?;
        (first == byte).then(|| self.0 = rest)
    }

    /// A zone abbreviation: three or more letters, or `<` and anything
    /// but `>` up to `>`.
    fn name(&mut self) -> Option<()> {
        if self.expect(b'<').is_some() {
            let end = self.0.iter().position(|byte| *byte == b'>')?;
            self.0 = &self.0[end + 1..];
            return (end > 0).then_some(());
        }
        let len = self
            .0
            .iter()
            .take_while(|byte| byte.is_ascii_alphabetic())
            .count();
        self.0 = &self.0[len..];
        (len >= 3).then_some(())
    }

    /// A number of at least one digit, at most 9999.
    fn number(&mut self) -> Option<i64> {
        let len = self
            .0
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if !(1..=4).contains(&len) {
            return None;
        }
        let (digits, rest) = self.0.split_at(len);
        self.0 = rest;
        digits.iter().try_fold(0, |total: i64, digit| {
            Some(total * 10 + i64::from(digit - b'0'))
        })
    }

    /// `[+-]hh[:mm[:ss]]` of at most `max_hours` hours, in seconds.
    fn hours(&mut self, max_hours: i64) -> Option<i32> {
        let negative = self.expect(b'-').is_some();
        if !negative {
            let _ = self.expect(b'+');
        }
        let hours = self.number().filter(|hours| *hours <= max_hours)?;
        let mut seconds = hours * 3600;
        for unit in [60, 1] {
            if self.expect(b':').is_none() {
                break;
            }
            seconds += self.number().filter(|part| *part < 60)? * unit;
        }
        let seconds = i32::try_from(seconds).ok()?;
        Some(if negative { -seconds } else { seconds })
    }

    /// `Jn`, `n` or `Mm.w.d`, then `/time`, 02:00 unless given.
    fn change(&mut self) -> Option<Change> {
        let day = if self.expect(b'J').is_some() {
            Day::Julian(self.number().filter(|day| (1..=365).contains(day))?)
        } else if self.expect(b'M').is_some() {
            let month = self.number().filter(|month| (1..=12).contains(month))?;
            self.expect(b'.')?;
            let week = self.number().filter(|week| (1..=5).contains(week))?;
            self.expect(b'.')?;
            let weekday = self.number().filter(|weekday| (0..=6).contains(weekday))?;
            Day::Month {
                month,
                week,
                weekday,
            }
        } else {
            Day::Ordinal(self.number().filter(|day| (0..=365).contains(day))?)
        };
        // RFC 8536 allows times from -167 to 167 hours.
        let time = if self.expect(b'/').is_some() {
            self.hours(167)?
        } else {
            2 * SECONDS_PER_HOUR
        };
        Some(Change { day, time })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i32 = 3600;

    /// Seconds after 1970 began at `hour`:`minute` UTC on that day.
    fn at(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> i64 {
        days_from_civil(year, month, day) * SECONDS_PER_DAY + hour * 3600 + minute * 60
    }

    fn header(version: u8, times: usize, types: usize) -> Vec<u8> {
        let mut header = b"TZif".to_vec();
        header.push(version);
        header.extend([0; 15]);
        for count in [0, 0, 0, times, types, 4] {
            header.extend(u32::try_from(count).unwrap().to_be_bytes());
        }
        header
    }

    fn block(offsets: &[i32], transitions: &[(i64, u8)], wide: bool) -> Vec<u8> {
        let mut block = Vec::new();
        for &(time, _) in transitions {
            if wide {
                block.extend(time.to_be_bytes());
            } else {
                block.extend(i32::try_from(time).unwrap().to_be_bytes());
            }
        }
        block.extend(transitions.iter().map(|&(_, index)| index));
        for &offset in offsets {
            block.extend(offset.to_be_bytes());
            block.extend([0, 0]);
        }
        block.extend(b"UTC\0");
        block
    }

    /// A `TZif` file of `version` (0 for 1) with these offsets, transitions
    /// to them by index, and `footer`.
    fn tzif(version: u8, offsets: &[i32], transitions: &[(i64, u8)], footer: &str) -> Vec<u8> {
        let mut file = header(version, transitions.len(), offsets.len());
        file.extend(block(offsets, transitions, false));
        if version != 0 {
            file.extend(header(version, transitions.len(), offsets.len()));
            file.extend(block(offsets, transitions, true));
            file.extend(format!("\n{footer}\n").bytes());
        }
        file
    }

    #[test]
    fn a_zone_file_gives_its_offsets_and_its_rule_past_them() {
        let spring = at(2024, 3, 31, 1, 0);
        let autumn = at(2024, 10, 27, 1, 0);
        let file = tzif(
            b'2',
            &[HOUR, 2 * HOUR],
            &[(spring, 1), (autumn, 0)],
            "CET-1CEST,M3.5.0,M10.5.0/3",
        );
        let rules = parse_tzif(&file).unwrap();
        assert_eq!(rules.offset_at(spring - 1), HOUR);
        assert_eq!(rules.offset_at(spring), 2 * HOUR);
        assert_eq!(rules.offset_at(autumn - 1), 2 * HOUR);
        // Past the last transition, the footer's rule: summer time from
        // the last Sunday of March, 31 March 2030, at 02:00 standard time,
        // to the last Sunday of October, 27 October 2030, at 03:00.
        assert_eq!(rules.offset_at(at(2030, 1, 15, 12, 0)), HOUR);
        assert_eq!(rules.offset_at(at(2030, 3, 31, 0, 59)), HOUR);
        assert_eq!(rules.offset_at(at(2030, 3, 31, 1, 0)), 2 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 7, 1, 12, 0)), 2 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 10, 27, 0, 59)), 2 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 10, 27, 1, 0)), HOUR);
        // Before the first, the first type's.
        assert_eq!(rules.offset_at(at(1900, 1, 1, 0, 0)), HOUR);

        // Version 1 files have only 32-bit times and no rule past them.
        let old = tzif(0, &[HOUR, 2 * HOUR], &[(spring, 1)], "");
        let rules = parse_tzif(&old).unwrap();
        assert_eq!(rules.offset_at(at(2030, 1, 15, 12, 0)), 2 * HOUR);
        assert_eq!(rules.offset_at(spring - 1), HOUR);

        // Without transitions, the rule holds throughout.
        let rules = parse_tzif(&tzif(b'3', &[-5 * HOUR], &[], "EST5EDT,M3.2.0,M11.1.0")).unwrap();
        assert_eq!(rules.offset_at(at(2030, 3, 10, 6, 59)), -5 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 3, 10, 7, 0)), -4 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 11, 3, 5, 59)), -4 * HOUR);
        assert_eq!(rules.offset_at(at(2030, 11, 3, 6, 0)), -5 * HOUR);
    }

    #[test]
    fn posix_rules_cover_both_hemispheres_fractional_offsets_and_day_forms() {
        let offset = |rule: &str, seconds| Posix::parse(rule).unwrap().offset_at(seconds);
        let sydney = "AEST-10AEDT,M10.1.0,M4.1.0/3";
        assert_eq!(offset(sydney, at(2030, 1, 15, 0, 0)), 11 * HOUR);
        assert_eq!(offset(sydney, at(2030, 7, 15, 0, 0)), 10 * HOUR);
        assert_eq!(
            offset("<+0530>-5:30", at(2030, 7, 15, 0, 0)),
            5 * HOUR + 1800
        );
        assert_eq!(offset("<-03>3", 0), -3 * HOUR);
        // Winter is the "daylight" time, an hour behind standard time.
        let dublin = "IST-1GMT0,M10.5.0,M3.5.0/1";
        assert_eq!(offset(dublin, at(2030, 1, 15, 12, 0)), 0);
        assert_eq!(offset(dublin, at(2030, 7, 15, 12, 0)), HOUR);
        // Days of the year, with and without 29 February, and times past
        // a day: DST all year round.
        let ordinal = "AAA0BBB,59/0,300/0";
        assert_eq!(offset(ordinal, at(2028, 2, 29, 12, 0)), HOUR);
        assert_eq!(offset(ordinal, at(2028, 2, 28, 12, 0)), 0);
        let julian = "AAA0BBB,J60/0,J300/0";
        assert_eq!(offset(julian, at(2028, 3, 1, 12, 0)), HOUR);
        assert_eq!(offset(julian, at(2028, 2, 29, 12, 0)), 0);
        let always = "EST5EDT,0/0,J365/25";
        assert_eq!(offset(always, at(2030, 1, 1, 12, 0)), -4 * HOUR);
        assert_eq!(offset(always, at(2030, 12, 31, 23, 0)), -4 * HOUR);
        for refused in [
            "",
            "CE-1",
            "<>-1",
            "CET",
            "CET-1CEST",
            "CET-1CEST,M3.5.0",
            "CET-1CEST,M13.5.0,M10.5.0",
            "CET-1CEST,M3.6.0,M10.5.0",
            "CET-1CEST,M3.5.7,M10.5.0",
            "CET-1CEST,J0,J300",
            "CET-1CEST,366,0",
            "CET-25",
            "CET-1:60",
            "CET-1CEST,M3.5.0/168,M10.5.0",
            "CET-1CEST,M3.5.0,M10.5.0 ",
        ] {
            assert_eq!(Posix::parse(refused), None, "{refused}");
        }
    }

    #[test]
    fn a_damaged_zone_file_is_no_zone_and_a_bad_rule_is_no_rule() {
        let good = tzif(b'2', &[HOUR], &[(0, 0)], "CET-1");
        assert!(parse_tzif(&good).is_some());
        for cut in [0, 4, 43, 50, good.len() - 8] {
            assert_eq!(parse_tzif(&good[..cut]), None, "cut at {cut}");
        }
        assert_eq!(parse_tzif(b"TZjf"), None);
        // A transition to a type the file doesn't have.
        assert_eq!(parse_tzif(&tzif(b'2', &[HOUR], &[(0, 1)], "")), None);
        assert_eq!(parse_tzif(&tzif(b'2', &[i32::MIN], &[], "")), None);
        assert_eq!(parse_tzif(&tzif(b'2', &[], &[], "")), None);
        // Counts no file could hold.
        let mut huge = header(b'2', 0, 1);
        huge[32..36].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(parse_tzif(&huge), None);
        // A footer that isn't a rule leaves the last transition's offset.
        let rules = parse_tzif(&tzif(b'2', &[HOUR, 2 * HOUR], &[(0, 1)], "nonsense")).unwrap();
        assert_eq!(rules.offset_at(at(2030, 1, 1, 0, 0)), 2 * HOUR);
    }

    #[test]
    fn a_zone_loads_by_name_from_the_database_or_falls_back_to_its_offset() {
        let database = std::env::temp_dir().join(format!("hotseat-zones-{}", std::process::id()));
        std::fs::create_dir_all(database.join("Europe")).unwrap();
        let file = tzif(b'2', &[HOUR], &[], "CET-1CEST,M3.5.0,M10.5.0/3");
        std::fs::write(database.join("Europe/Amsterdam"), file).unwrap();
        std::fs::write(database.join("secret"), b"TZif").unwrap();

        let zone = TimeZone::load_from(&database, "Europe/Amsterdam", Some(-300));
        assert_eq!(zone.name(), Some("Europe/Amsterdam"));
        assert_eq!(zone.offset_at(at(2030, 7, 1, 12, 0)), 2 * HOUR);
        assert_eq!(
            zone.wall_time(UNIX_EPOCH + Duration::from_mins(1)),
            UNIX_EPOCH + Duration::from_mins(61)
        );
        assert_eq!(zone.wall_seconds(-i64::from(HOUR)), 0);

        // No such zone, or no zone at all: the offset, if it could be one.
        for name in ["Mars/Olympus", "../secret", "Europe/../secret", ""] {
            let zone = TimeZone::load_from(&database, name, Some(-150));
            assert_eq!((zone.name(), zone.offset_at(0)), (None, -9000), "{name}");
        }
        let zone = TimeZone::load_from(&database, "Mars/Olympus", Some(900));
        assert_eq!(zone.offset_at(0), 0);
        let zone = TimeZone::load_from(&database, "Mars/Olympus", None);
        assert_eq!(zone, TimeZone::default());
        let west = TimeZone::load_from(&database, "", Some(-60));
        assert_eq!(
            west.wall_time(UNIX_EPOCH + Duration::from_secs(7200)),
            UNIX_EPOCH + Duration::from_secs(3600)
        );
        std::fs::remove_dir_all(&database).unwrap();
    }

    #[test]
    fn posix_rules_handle_transitions_crossing_new_year() {
        // Southern hemisphere ending at Jan 1 00:00 DST (13:00 UTC Dec 31).
        let south = Posix::parse("AEST-10AEDT,M10.1.0,J1/0").unwrap();
        assert_eq!(south.offset_at(at(2030, 12, 31, 12, 30)), 11 * HOUR);
        assert_eq!(south.offset_at(at(2030, 12, 31, 13, 30)), 10 * HOUR);

        // Northern hemisphere ending past Dec 31 24:00 (06:00 UTC Jan 1).
        let late = Posix::parse("EST5EDT,M3.2.0,J365/26").unwrap();
        assert_eq!(late.offset_at(at(2031, 1, 1, 5, 30)), -4 * HOUR);
        assert_eq!(late.offset_at(at(2031, 1, 1, 6, 30)), -5 * HOUR);

        // Negative start time crossing back into Dec 31 (21:00 UTC Dec 31).
        let early = Posix::parse("CET-1CEST,J1/-2,M10.5.0/3").unwrap();
        assert_eq!(early.offset_at(at(2030, 12, 31, 20, 30)), HOUR);
        assert_eq!(early.offset_at(at(2030, 12, 31, 22, 0)), 2 * HOUR);

        // All-year DST with tied boundary (`0/0` == previous `J365/25`).
        let always = Posix::parse("IST-1GMT0,0/0,J365/25").unwrap();
        assert_eq!(always.offset_at(at(2030, 1, 1, 0, 0)), 0);
        assert_eq!(always.offset_at(at(2030, 12, 31, 23, 59)), 0);
    }

    #[test]
    fn fixed_offset_zones_round_trip_through_env_tzif_and_runtime_file() {
        let dir = std::env::temp_dir().join(format!("hotseat-tz-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = dir.join(RUNTIME_TIME_ZONE);
        let localtime = dir.join("localtime");

        for (minutes, expected_env) in [(0, "UTC0"), (330, "UTC-5:30"), (-300, "UTC+5")] {
            let zone = TimeZone::load("", Some(minutes));
            assert_eq!(zone.env_value(), expected_env);
            let tzif = zone.fixed_tzif();
            let parsed = parse_tzif(&tzif).expect("valid fixed-offset TZif");
            assert_eq!(parsed.offset_at(0), i32::from(minutes) * 60);

            std::fs::write(&runtime, expected_env).unwrap();
            let loaded = TimeZone::read_local_from(Some(&runtime), &dir, &localtime);
            assert_eq!(loaded.offset_at(0), i32::from(minutes) * 60);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

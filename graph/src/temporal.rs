//! Temporal values and points (offset-based time zones only; named zones arrive with a tz
//! database in a later release).

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub(crate) fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub(crate) fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// ISO weekday, Monday = 1.
pub(crate) fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7) + 1
}

/// ISO week-based `(year, week)`.
pub(crate) fn iso_week(days: i64) -> (i64, i64) {
    let (y, _, _) = civil_from_days(days);
    let wd = weekday(days);
    let doy = days - days_from_civil(y, 1, 1) + 1;
    let mut week = (doy - wd + 10) / 7;
    let mut wy = y;
    if week < 1 {
        wy = y - 1;
        let dec31 = days_from_civil(wy, 12, 31);
        week = iso_week(dec31).1;
    } else if week == 53 {
        let jan1_next = days_from_civil(y + 1, 1, 1);
        if weekday(jan1_next) <= 4 {
            week = 1;
            wy = y + 1;
        }
    }
    (wy, week)
}

/// Days of the Monday starting ISO week 1 of `year`.
pub(crate) fn iso_week1_monday(year: i64) -> i64 {
    let jan4 = days_from_civil(year, 1, 4);
    jan4 - (weekday(jan4) - 1)
}

/// A Cypher duration: months, days, seconds and nanoseconds, kept separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Duration {
    /// Months (years are twelve months).
    pub months: i64,
    /// Days.
    pub days: i64,
    /// Seconds.
    pub seconds: i64,
    /// Nanoseconds within the second (0..1e9 once normalized).
    pub nanos: i64,
}

impl Duration {
    pub(crate) fn normalized(mut self) -> Self {
        self.seconds += self.nanos.div_euclid(NANOS_PER_SEC);
        self.nanos = self.nanos.rem_euclid(NANOS_PER_SEC);
        self
    }
    pub(crate) fn neg(self) -> Self {
        Self {
            months: -self.months,
            days: -self.days,
            seconds: -self.seconds,
            nanos: -self.nanos,
        }
        .normalized()
    }
    pub(crate) fn add(self, o: Self) -> Self {
        Self {
            months: self.months + o.months,
            days: self.days + o.days,
            seconds: self.seconds + o.seconds,
            nanos: self.nanos + o.nanos,
        }
        .normalized()
    }
    pub(crate) fn mul(self, k: f64) -> Self {
        let months = self.months as f64 * k;
        let m = months.trunc();
        let days = self.days as f64 * k + (months - m) * 30.436875;
        let d = days.trunc();
        let secs = self.seconds as f64 * k + (days - d) * 86_400.0 + self.nanos as f64 * k / 1e9;
        let total_nanos = (secs * 1e9).round() as i128;
        Self {
            months: m as i64,
            days: d as i64,
            seconds: (total_nanos.div_euclid(1_000_000_000)) as i64,
            nanos: (total_nanos.rem_euclid(1_000_000_000)) as i64,
        }
    }
    fn sort_key(&self) -> (i64, i64, i64, i64) {
        (self.months, self.days, self.seconds, self.nanos)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self.normalized();
        if d.months == 0 && d.days == 0 && d.seconds == 0 && d.nanos == 0 {
            return write!(f, "PT0S");
        }
        write!(f, "P")?;
        let (y, mo) = (d.months / 12, d.months % 12);
        if y != 0 {
            write!(f, "{y}Y")?;
        }
        if mo != 0 {
            write!(f, "{mo}M")?;
        }
        if d.days != 0 {
            write!(f, "{}D", d.days)?;
        }
        if d.seconds != 0 || d.nanos != 0 {
            write!(f, "T")?;
            // Carry the sign of the whole time part.
            let total_nanos = d.seconds as i128 * 1_000_000_000 + d.nanos as i128;
            let neg = total_nanos < 0;
            let a = total_nanos.unsigned_abs();
            let (h, rem) = (a / 3_600_000_000_000, a % 3_600_000_000_000);
            let (mi, rem) = (rem / 60_000_000_000, rem % 60_000_000_000);
            let (s, ns) = (rem / 1_000_000_000, rem % 1_000_000_000);
            let sign = if neg { "-" } else { "" };
            if h != 0 {
                write!(f, "{sign}{h}H")?;
            }
            if mi != 0 {
                write!(f, "{sign}{mi}M")?;
            }
            if s != 0 || ns != 0 {
                write!(f, "{sign}{s}")?;
                if ns != 0 {
                    let frac = format!("{ns:09}");
                    write!(f, ".{}", frac.trim_end_matches('0'))?;
                }
                write!(f, "S")?;
            }
        }
        Ok(())
    }
}

/// A date and/or time value. Dates are days since 1970-01-01; times are nanoseconds since
/// midnight; offsets are seconds east of UTC.
#[derive(Debug, Clone, PartialEq)]
pub enum Temporal {
    /// `date`
    Date {
        /// Days since the epoch.
        days: i64,
    },
    /// `localtime`
    LocalTime {
        /// Nanoseconds since midnight.
        nanos: i64,
    },
    /// `time`
    Time {
        /// Nanoseconds since midnight (local to `offset`).
        nanos: i64,
        /// Seconds east of UTC.
        offset: i32,
    },
    /// `localdatetime`
    LocalDateTime {
        /// Days since the epoch.
        days: i64,
        /// Nanoseconds since midnight.
        nanos: i64,
    },
    /// `datetime`
    DateTime {
        /// Local days since the epoch.
        days: i64,
        /// Local nanoseconds since midnight.
        nanos: i64,
        /// Seconds east of UTC.
        offset: i32,
        /// Zone name as written, if any.
        zone: Option<Arc<str>>,
    },
    /// `duration`
    Duration(Duration),
}

impl Temporal {
    /// A `datetime` for a UTC instant in a named IANA time zone, or `None` if the zone is unknown or
    /// the instant is out of range.
    pub fn zoned_from_utc(utc_seconds: i64, nanos: i64, zone: &str) -> Option<Temporal> {
        crate::exec::temporal_fns::zoned_from_utc(utc_seconds, nanos, zone).ok()
    }
}

pub(crate) fn fmt_offset(f: &mut fmt::Formatter<'_>, off: i32) -> fmt::Result {
    if off == 0 {
        return write!(f, "Z");
    }
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    let (h, m, s) = (a / 3600, (a % 3600) / 60, a % 60);
    write!(f, "{sign}{h:02}:{m:02}")?;
    if s != 0 {
        write!(f, ":{s:02}")?;
    }
    Ok(())
}

fn fmt_time(f: &mut fmt::Formatter<'_>, nanos: i64) -> fmt::Result {
    let s_total = nanos / NANOS_PER_SEC;
    let ns = nanos % NANOS_PER_SEC;
    let (h, m, s) = (s_total / 3600, (s_total % 3600) / 60, s_total % 60);
    write!(f, "{h:02}:{m:02}")?;
    if s != 0 || ns != 0 {
        write!(f, ":{s:02}")?;
        if ns != 0 {
            let frac = format!("{ns:09}");
            write!(f, ".{}", frac.trim_end_matches('0'))?;
        }
    }
    Ok(())
}

fn fmt_date(f: &mut fmt::Formatter<'_>, days: i64) -> fmt::Result {
    let (y, m, d) = civil_from_days(days);
    if (0..=9999).contains(&y) {
        write!(f, "{y:04}-{m:02}-{d:02}")
    } else if y < 0 {
        write!(f, "-{:04}-{m:02}-{d:02}", -y)
    } else {
        write!(f, "+{y}-{m:02}-{d:02}")
    }
}

impl fmt::Display for Temporal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Temporal::Date { days } => fmt_date(f, *days),
            Temporal::LocalTime { nanos } => fmt_time(f, *nanos),
            Temporal::Time { nanos, offset } => {
                fmt_time(f, *nanos)?;
                fmt_offset(f, *offset)
            }
            Temporal::LocalDateTime { days, nanos } => {
                fmt_date(f, *days)?;
                write!(f, "T")?;
                fmt_time(f, *nanos)
            }
            Temporal::DateTime {
                days,
                nanos,
                offset,
                zone,
            } => {
                fmt_date(f, *days)?;
                write!(f, "T")?;
                fmt_time(f, *nanos)?;
                fmt_offset(f, *offset)?;
                if let Some(z) = zone {
                    write!(f, "[{z}]")?;
                }
                Ok(())
            }
            Temporal::Duration(d) => write!(f, "{d}"),
        }
    }
}

impl Temporal {
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Temporal::Date { .. } => "Date",
            Temporal::LocalTime { .. } => "LocalTime",
            Temporal::Time { .. } => "Time",
            Temporal::LocalDateTime { .. } => "LocalDateTime",
            Temporal::DateTime { .. } => "DateTime",
            Temporal::Duration(_) => "Duration",
        }
    }

    fn kind_rank(&self) -> u8 {
        match self {
            Temporal::Date { .. } => 0,
            Temporal::LocalTime { .. } => 1,
            Temporal::Time { .. } => 2,
            Temporal::LocalDateTime { .. } => 3,
            Temporal::DateTime { .. } => 4,
            Temporal::Duration(_) => 5,
        }
    }

    /// Ordering between values of the same kind (`None` across kinds). Durations have no
    /// natural order in Cypher, but a deterministic one is needed for `ORDER BY`.
    pub(crate) fn cmp_same_kind(&self, other: &Self) -> Option<Ordering> {
        use Temporal::*;
        Some(match (self, other) {
            (Date { days: a }, Date { days: b }) => a.cmp(b),
            (LocalTime { nanos: a }, LocalTime { nanos: b }) => a.cmp(b),
            (
                Time {
                    nanos: a,
                    offset: oa,
                },
                Time {
                    nanos: b,
                    offset: ob,
                },
            ) => (a - i64::from(*oa) * NANOS_PER_SEC).cmp(&(b - i64::from(*ob) * NANOS_PER_SEC)),
            (LocalDateTime { days: a, nanos: x }, LocalDateTime { days: b, nanos: y }) => {
                (a, x).cmp(&(b, y))
            }
            (DateTime { .. }, DateTime { .. }) => self.instant()?.cmp(&other.instant()?),
            (Duration(a), Duration(b)) => a.normalized().sort_key().cmp(&b.normalized().sort_key()),
            _ => return None,
        })
    }

    /// Total order across kinds, for `ORDER BY`.
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        self.kind_rank()
            .cmp(&other.kind_rank())
            .then_with(|| self.cmp_same_kind(other).unwrap_or(Ordering::Equal))
    }

    /// Nanoseconds since the epoch, UTC, for a `DateTime`.
    pub(crate) fn instant(&self) -> Option<i128> {
        match self {
            Temporal::DateTime {
                days,
                nanos,
                offset,
                ..
            } => Some(
                i128::from(*days) * i128::from(NANOS_PER_DAY) + i128::from(*nanos)
                    - i128::from(*offset) * i128::from(NANOS_PER_SEC),
            ),
            _ => None,
        }
    }

    pub(crate) fn equals(&self, other: &Self) -> bool {
        match (self, other) {
            (Temporal::Duration(a), Temporal::Duration(b)) => a.normalized() == b.normalized(),
            _ => self.cmp_same_kind(other) == Some(Ordering::Equal),
        }
    }
}

fn digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

pub(crate) fn make_date(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

pub(crate) fn parse_date(s: &str) -> Option<i64> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let sign = if neg { -1 } else { 1 };
    if let Some((ys, rest)) = body.split_once("-W") {
        let y = digits(ys)? * sign;
        let (w, d) = match rest.split_once('-') {
            Some((w, d)) => (digits(w)?, digits(d)?),
            None => (digits(rest)?, 1),
        };
        return week_date(y, w, d);
    }
    if let Some((ys, rest)) = body.split_once('W')
        && ys.len() == 4
    {
        let y = digits(ys)? * sign;
        let (w, d) = match rest.len() {
            2 => (digits(rest)?, 1),
            3 => (digits(&rest[..2])?, digits(&rest[2..])?),
            _ => return None,
        };
        return week_date(y, w, d);
    }
    let parts: Vec<&str> = body.split('-').collect();
    match parts.as_slice() {
        [y] if y.len() == 4 => make_date(digits(y)? * sign, 1, 1),
        [y] if y.len() == 6 => make_date(digits(&y[..4])? * sign, digits(&y[4..])?, 1),
        [y] if y.len() == 7 => ordinal(digits(&y[..4])? * sign, digits(&y[4..])?),
        [y] if y.len() == 8 => {
            make_date(digits(&y[..4])? * sign, digits(&y[4..6])?, digits(&y[6..])?)
        }
        [y, m] if y.len() == 4 && m.len() == 2 => make_date(digits(y)? * sign, digits(m)?, 1),
        [y, o] if y.len() == 4 && o.len() == 3 => ordinal(digits(y)? * sign, digits(o)?),
        [y, m, d] if y.len() == 4 && m.len() == 2 && d.len() == 2 => {
            make_date(digits(y)? * sign, digits(m)?, digits(d)?)
        }
        _ => None,
    }
}

fn ordinal(y: i64, doy: i64) -> Option<i64> {
    let max = if is_leap(y) { 366 } else { 365 };
    (1..=max)
        .contains(&doy)
        .then(|| days_from_civil(y, 1, 1) + doy - 1)
}

pub(crate) fn week_date(y: i64, w: i64, d: i64) -> Option<i64> {
    if !(1..=7).contains(&d) || !(1..=53).contains(&w) {
        return None;
    }
    let days = iso_week1_monday(y) + (w - 1) * 7 + d - 1;
    if w == 53 && iso_week(days).1 != 53 {
        return None;
    }
    Some(days)
}

/// Parses `HH[:MM[:SS[.f]]]` or the compact form into nanoseconds since midnight.
pub(crate) fn parse_time_of_day(s: &str) -> Option<i64> {
    let (main, frac) = match s.split_once('.') {
        Some((m, f)) => (m, Some(f)),
        None => (s, None),
    };
    let (h, mi, sec) = if main.contains(':') {
        let p: Vec<&str> = main.split(':').collect();
        match p.as_slice() {
            [h] if h.len() == 2 => (digits(h)?, 0, 0),
            [h, m] if h.len() == 2 && m.len() == 2 => (digits(h)?, digits(m)?, 0),
            [h, m, s] if h.len() == 2 && m.len() == 2 && s.len() == 2 => {
                (digits(h)?, digits(m)?, digits(s)?)
            }
            _ => return None,
        }
    } else {
        match main.len() {
            2 => (digits(main)?, 0, 0),
            4 => (digits(&main[..2])?, digits(&main[2..])?, 0),
            6 => (
                digits(&main[..2])?,
                digits(&main[2..4])?,
                digits(&main[4..])?,
            ),
            _ => return None,
        }
    };
    if h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let mut nanos = 0i64;
    if let Some(f) = frac {
        if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nanos = format!("{f:0<9}").parse().ok()?;
    }
    Some(((h * 60 + mi) * 60 + sec) * NANOS_PER_SEC + nanos)
}

pub(crate) fn parse_offset(s: &str) -> Option<i32> {
    if s == "Z" {
        return Some(0);
    }
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let b = &s[1..];
    let digs: String = b.chars().filter(|c| *c != ':').collect();
    let (h, m, sec) = match digs.len() {
        2 => (digits(&digs)?, 0, 0),
        4 => (digits(&digs[..2])?, digits(&digs[2..])?, 0),
        6 => (
            digits(&digs[..2])?,
            digits(&digs[2..4])?,
            digits(&digs[4..])?,
        ),
        _ => return None,
    };
    if h > 18 || m > 59 || sec > 59 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60 + sec) as i32)
}

/// Splits a trailing offset (`Z`, `+hh:mm`, `-hhmm`) off a time string.
fn split_offset(s: &str) -> (&str, Option<&str>) {
    if let Some(r) = s.strip_suffix('Z') {
        return (r, Some("Z"));
    }
    if let Some(i) = s.rfind(['+', '-']) {
        return (&s[..i], Some(&s[i..]));
    }
    (s, None)
}

pub(crate) struct ParsedTime {
    pub nanos: i64,
    pub offset: Option<i32>,
    pub zone: Option<Arc<str>>,
}

pub(crate) fn parse_time(s: &str) -> Option<ParsedTime> {
    let (s, zone) = match s.split_once('[') {
        Some((a, z)) => (a, Some(z.strip_suffix(']')?)),
        None => (s, None),
    };
    let (t, off) = split_offset(s);
    let nanos = parse_time_of_day(t)?;
    let offset = match off {
        Some(o) => Some(parse_offset(o)?),
        None => None,
    };
    Some(ParsedTime {
        nanos,
        offset,
        zone: zone.map(Arc::from),
    })
}

/// Parses a date-time string `date T time[offset][zone]`.
pub(crate) fn parse_datetime(s: &str) -> Option<(i64, ParsedTime)> {
    let (d, t) = s.split_once('T')?;
    Some((parse_date(d)?, parse_time(t)?))
}

/// Parses an ISO-8601 duration such as `P1Y2M3DT4H5M6.5S` or `P0001-02-03T04:05:06`.
pub(crate) fn parse_duration(s: &str) -> Option<Duration> {
    let body = s.strip_prefix('P')?;
    let (date_part, time_part) = match body.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (body, None),
    };
    let mut d = Duration {
        months: 0,
        days: 0,
        seconds: 0,
        nanos: 0,
    };
    if date_part.contains('-') && time_part.is_some() || date_part.contains('-') {
        // Alternative format PYYYY-MM-DDTHH:MM:SS
        let p: Vec<&str> = date_part.split('-').collect();
        if p.len() == 3 {
            d.months = digits(p[0])? * 12 + digits(p[1])?;
            d.days = digits(p[2])?;
            if let Some(t) = time_part {
                let n = parse_time_of_day(t)?;
                d.seconds = n / NANOS_PER_SEC;
                d.nanos = n % NANOS_PER_SEC;
            }
            return Some(d);
        }
        return None;
    }
    let mut num = String::new();
    for c in date_part.chars() {
        if c.is_ascii_digit() || c == '.' || c == '-' {
            num.push(c);
            continue;
        }
        let v: f64 = num.parse().ok()?;
        num.clear();
        match c {
            'Y' => d.months += (v * 12.0).round() as i64,
            'M' => {
                d.months += v.trunc() as i64;
                d.days += (v.fract() * 30.436875).trunc() as i64;
            }
            'W' => d.days += (v * 7.0).trunc() as i64,
            'D' => {
                d.days += v.trunc() as i64;
                d.seconds += (v.fract() * 86_400.0).trunc() as i64;
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        return None;
    }
    if let Some(t) = time_part {
        if t.is_empty() {
            return None;
        }
        for c in t.chars() {
            if c.is_ascii_digit() || c == '.' || c == '-' {
                num.push(c);
                continue;
            }
            let v: f64 = num.parse().ok()?;
            num.clear();
            let nanos = (v * 1e9).round() as i128;
            let total = match c {
                'H' => nanos * 3600,
                'M' => nanos * 60,
                'S' => nanos,
                _ => return None,
            };
            d.seconds += total.div_euclid(1_000_000_000) as i64;
            d.nanos += total.rem_euclid(1_000_000_000) as i64;
        }
        if !num.is_empty() {
            return None;
        }
    }
    Some(d.normalized())
}

pub(crate) const NANOS_DAY: i64 = NANOS_PER_DAY;
pub(crate) const NANOS_SEC: i64 = NANOS_PER_SEC;

/// A spatial point. `srid` 7203 = Cartesian 2D, 9157 = Cartesian 3D, 4326 = WGS-84 2D,
/// 4979 = WGS-84 3D.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Spatial reference id.
    pub srid: u32,
    /// x or longitude.
    pub x: f64,
    /// y or latitude.
    pub y: f64,
    /// z or height.
    pub z: Option<f64>,
}

impl Point {
    pub(crate) fn is_geographic(&self) -> bool {
        self.srid == 4326 || self.srid == 4979
    }

    /// Euclidean or great-circle distance; `None` for points of different coordinate systems.
    pub(crate) fn distance(&self, o: &Point) -> Option<f64> {
        if self.srid != o.srid {
            return None;
        }
        if self.is_geographic() {
            let (la1, lo1, la2, lo2) = (
                self.y.to_radians(),
                self.x.to_radians(),
                o.y.to_radians(),
                o.x.to_radians(),
            );
            let a = ((la2 - la1) / 2.0).sin().powi(2)
                + la1.cos() * la2.cos() * ((lo2 - lo1) / 2.0).sin().powi(2);
            let d = 2.0 * 6_371_000.0 * a.sqrt().asin();
            let dz = self.z.unwrap_or(0.0) - o.z.unwrap_or(0.0);
            Some((d * d + dz * dz).sqrt())
        } else {
            let (dx, dy) = (self.x - o.x, self.y - o.y);
            let dz = self.z.unwrap_or(0.0) - o.z.unwrap_or(0.0);
            Some((dx * dx + dy * dy + dz * dz).sqrt())
        }
    }
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (xn, yn) = if self.is_geographic() {
            ("longitude", "latitude")
        } else {
            ("x", "y")
        };
        write!(f, "point({{")?;
        write!(f, "{xn}: {:?}, {yn}: {:?}", self.x, self.y)?;
        if let Some(z) = self.z {
            write!(
                f,
                ", {}: {z:?}",
                if self.is_geographic() { "height" } else { "z" }
            )?;
        }
        write!(f, ", srid: {}}})", self.srid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for d in [-800_000, -1, 0, 1, 365, 10_957, 19_000, 800_000] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday(0), 4, "1970-01-01 was a Thursday");
    }

    #[test]
    fn iso_weeks() {
        let d = parse_date("2015-W30-2").unwrap();
        assert_eq!(civil_from_days(d), (2015, 7, 21));
        assert_eq!(iso_week(d), (2015, 30));
        assert_eq!(iso_week(parse_date("2016-01-03").unwrap()), (2015, 53));
        assert_eq!(
            parse_date("2015202"),
            Some(parse_date("2015-07-21").unwrap())
        );
    }

    #[test]
    fn formatting() {
        let t = Temporal::DateTime {
            days: parse_date("2015-07-21").unwrap(),
            nanos: parse_time_of_day("21:40:32.142").unwrap(),
            offset: 3600,
            zone: None,
        };
        assert_eq!(t.to_string(), "2015-07-21T21:40:32.142+01:00");
        assert_eq!(
            Temporal::LocalTime {
                nanos: 3600 * NANOS_SEC
            }
            .to_string(),
            "01:00"
        );
        let d = parse_duration("P1Y2M3DT4H5M6.5S").unwrap();
        assert_eq!(d.to_string(), "P1Y2M3DT4H5M6.5S");
        assert_eq!(parse_duration("PT0S").unwrap().to_string(), "PT0S");
    }

    #[test]
    fn datetime_equality_is_by_instant() {
        let a = parse_datetime("2015-07-21T21:40:32+02:00").unwrap();
        let b = parse_datetime("2015-07-21T19:40:32Z").unwrap();
        let mk = |p: (i64, ParsedTime)| Temporal::DateTime {
            days: p.0,
            nanos: p.1.nanos,
            offset: p.1.offset.unwrap(),
            zone: None,
        };
        assert!(mk(a).equals(&mk(b)));
    }
}

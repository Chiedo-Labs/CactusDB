//! Temporal constructors, component access, truncation, arithmetic and durations between values.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{LocalResult, NaiveDate, Offset, TimeZone};
use chrono_tz::Tz;

use super::val::Val;
use crate::error::{Error, Result};
use crate::temporal::{
    self as t, Duration, NANOS_DAY, NANOS_SEC, Temporal, civil_from_days, days_from_civil,
    days_in_month, iso_week, iso_week1_monday, weekday,
};

pub(crate) fn lookup(lower: &str) -> Option<(&'static str, usize, usize)> {
    const T: &[(&str, usize, usize)] = &[
        ("date", 0, 1),
        ("date.transaction", 0, 1),
        ("date.statement", 0, 1),
        ("date.realtime", 0, 1),
        ("date.truncate", 2, 3),
        ("datetime", 0, 1),
        ("datetime.transaction", 0, 1),
        ("datetime.statement", 0, 1),
        ("datetime.realtime", 0, 1),
        ("datetime.truncate", 2, 3),
        ("datetime.fromepoch", 2, 2),
        ("datetime.fromepochmillis", 1, 1),
        ("localdatetime", 0, 1),
        ("localdatetime.transaction", 0, 1),
        ("localdatetime.statement", 0, 1),
        ("localdatetime.realtime", 0, 1),
        ("localdatetime.truncate", 2, 3),
        ("time", 0, 1),
        ("time.transaction", 0, 1),
        ("time.statement", 0, 1),
        ("time.realtime", 0, 1),
        ("time.truncate", 2, 3),
        ("localtime", 0, 1),
        ("localtime.transaction", 0, 1),
        ("localtime.statement", 0, 1),
        ("localtime.realtime", 0, 1),
        ("localtime.truncate", 2, 3),
        ("duration", 1, 1),
        ("duration.between", 2, 2),
        ("duration.inmonths", 2, 2),
        ("duration.indays", 2, 2),
        ("duration.inseconds", 2, 2),
    ];
    T.iter()
        .find(|(n, ..)| *n == lower)
        .map(|(n, a, b)| (*n, *a, *b))
}

fn arg_err(msg: impl Into<String>) -> Error {
    Error::argument(format!("InvalidArgumentValue: {}", msg.into()))
}

fn now_parts() -> (i64, i64) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    (
        secs.div_euclid(86_400),
        (secs.rem_euclid(86_400)) * NANOS_SEC + i64::from(d.subsec_nanos()),
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Date,
    LocalTime,
    Time,
    LocalDateTime,
    DateTime,
}

fn kind_of(name: &str) -> Option<Kind> {
    let base = name.split('.').next().unwrap_or(name);
    Some(match base {
        "date" => Kind::Date,
        "localtime" => Kind::LocalTime,
        "time" => Kind::Time,
        "localdatetime" => Kind::LocalDateTime,
        "datetime" => Kind::DateTime,
        _ => return None,
    })
}

type Fields = BTreeMap<String, Val>;

fn int_field(m: &Fields, k: &str) -> Result<Option<i64>> {
    match m.get(k) {
        None | Some(Val::Null) => Ok(None),
        Some(Val::Int(i)) => Ok(Some(*i)),
        Some(Val::Float(f)) if f.fract() == 0.0 => Ok(Some(*f as i64)),
        Some(other) => Err(Error::type_error(format!(
            "InvalidArgumentType: {k} must be an integer, got {}",
            other.type_name()
        ))),
    }
}

/// The date, local time and offset parts of a temporal value (if it has them).
struct Parts {
    days: Option<i64>,
    nanos: Option<i64>,
    offset: Option<i32>,
    zone: Option<Arc<str>>,
}

fn parts_of(v: &Temporal) -> Parts {
    match v {
        Temporal::Date { days } => Parts {
            days: Some(*days),
            nanos: None,
            offset: None,
            zone: None,
        },
        Temporal::LocalTime { nanos } => Parts {
            days: None,
            nanos: Some(*nanos),
            offset: None,
            zone: None,
        },
        Temporal::Time { nanos, offset } => Parts {
            days: None,
            nanos: Some(*nanos),
            offset: Some(*offset),
            zone: None,
        },
        Temporal::LocalDateTime { days, nanos } => Parts {
            days: Some(*days),
            nanos: Some(*nanos),
            offset: None,
            zone: None,
        },
        Temporal::DateTime {
            days,
            nanos,
            offset,
            zone,
        } => Parts {
            days: Some(*days),
            nanos: Some(*nanos),
            offset: Some(*offset),
            zone: zone.clone(),
        },
        Temporal::Duration(_) => Parts {
            days: None,
            nanos: None,
            offset: None,
            zone: None,
        },
    }
}

enum Zone {
    Fixed(i32),
    Named(Arc<str>),
}

fn parse_zone(s: &str) -> Result<Zone> {
    if let Some(o) = t::parse_offset(s) {
        return Ok(Zone::Fixed(o));
    }
    if s.eq_ignore_ascii_case("utc") {
        return Ok(Zone::Fixed(0));
    }
    if s.parse::<Tz>().is_ok() {
        return Ok(Zone::Named(Arc::from(s)));
    }
    Err(arg_err(format!("unknown time zone `{s}`")))
}

fn naive(days: i64, nanos: i64) -> Option<chrono::NaiveDateTime> {
    NaiveDate::from_num_days_from_ce_opt(i32::try_from(days + 719_163).ok()?)?.and_hms_nano_opt(
        (nanos / (3600 * NANOS_SEC)) as u32,
        (nanos / (60 * NANOS_SEC) % 60) as u32,
        (nanos / NANOS_SEC % 60) as u32,
        (nanos % NANOS_SEC) as u32,
    )
}

/// Offset of a named zone at a local date-time (the earlier one when ambiguous; a gap resolves
/// with the offset in force just after it).
fn offset_for_local(zone: &str, days: i64, nanos: i64) -> Result<i32> {
    let tz: Tz = zone
        .parse()
        .map_err(|_| arg_err(format!("unknown time zone `{zone}`")))?;
    let nd = naive(days, nanos).ok_or_else(|| arg_err("date out of range"))?;
    Ok(match tz.offset_from_local_datetime(&nd) {
        LocalResult::Single(o) | LocalResult::Ambiguous(o, _) => o.fix().local_minus_utc(),
        LocalResult::None => {
            match tz.offset_from_local_datetime(&(nd + chrono::Duration::hours(3))) {
                LocalResult::Single(o) | LocalResult::Ambiguous(o, _) => o.fix().local_minus_utc(),
                LocalResult::None => 0,
            }
        }
    })
}

/// Offset of a named zone at a UTC instant.
fn offset_for_utc(zone: &str, days: i64, nanos: i64) -> Result<i32> {
    let tz: Tz = zone
        .parse()
        .map_err(|_| arg_err(format!("unknown time zone `{zone}`")))?;
    let nd = naive(days, nanos).ok_or_else(|| arg_err("date out of range"))?;
    Ok(tz.offset_from_utc_datetime(&nd).fix().local_minus_utc())
}

/// A zoned date-time for a UTC instant (`utc_seconds` since the epoch plus `nanos`) in a named
/// zone. Used by the Bolt server to read a driver's `DateTimeZoneId` parameter.
pub(crate) fn zoned_from_utc(utc_seconds: i64, nanos: i64, zone: &str) -> Result<Temporal> {
    const DAY: i128 = 86_400 * NANOS_SEC as i128;
    let total = i128::from(utc_seconds) * i128::from(NANOS_SEC) + i128::from(nanos);
    let utc_days =
        i64::try_from(total.div_euclid(DAY)).map_err(|_| arg_err("date out of range"))?;
    let utc_nanos =
        i64::try_from(total.rem_euclid(DAY)).map_err(|_| arg_err("date out of range"))?;
    let offset = offset_for_utc(zone, utc_days, utc_nanos)?;
    let local = total + i128::from(offset) * i128::from(NANOS_SEC);
    Ok(Temporal::DateTime {
        days: i64::try_from(local.div_euclid(DAY)).map_err(|_| arg_err("date out of range"))?,
        nanos: i64::try_from(local.rem_euclid(DAY)).map_err(|_| arg_err("date out of range"))?,
        offset,
        zone: Some(Arc::from(zone)),
    })
}

/// Re-resolves the offset of a zoned date-time after its local fields changed.
pub(crate) fn rezone(v: Temporal) -> Result<Temporal> {
    match v {
        Temporal::DateTime {
            days,
            nanos,
            zone: Some(z),
            ..
        } => {
            let offset = offset_for_local(&z, days, nanos)?;
            Ok(Temporal::DateTime {
                days,
                nanos,
                offset,
                zone: Some(z),
            })
        }
        other => Ok(other),
    }
}

fn date_from_fields(m: &Fields, base: Option<i64>) -> Result<i64> {
    let (by, bm, bd) = base.map_or((None, None, None), |d| {
        let (y, mo, dd) = civil_from_days(d);
        (Some(y), Some(mo), Some(dd))
    });
    let year = int_field(m, "year")?.or(by);
    if let Some(w) = int_field(m, "week")? {
        let y = year.ok_or_else(|| arg_err("year is required with week"))?;
        let dow = int_field(m, "dayOfWeek")?
            .or(base.map(weekday))
            .unwrap_or(1);
        return t::week_date(y, w, dow).ok_or_else(|| arg_err("invalid week date"));
    }
    if let Some(q) = int_field(m, "quarter")? {
        let y = year.ok_or_else(|| arg_err("year is required with quarter"))?;
        let doq = int_field(m, "dayOfQuarter")?.unwrap_or_else(|| {
            base.map_or(1, |b| {
                let (yy, mm, dd) = civil_from_days(b);
                let qstart = days_from_civil(yy, (mm - 1) / 3 * 3 + 1, 1);
                days_from_civil(yy, mm, dd) - qstart + 1
            })
        });
        if !(1..=4).contains(&q) {
            return Err(arg_err("quarter out of range"));
        }
        let start = days_from_civil(y, (q - 1) * 3 + 1, 1);
        return Ok(start + doq - 1);
    }
    if let Some(o) = int_field(m, "ordinalDay")? {
        let y = year.ok_or_else(|| arg_err("year is required with ordinalDay"))?;
        return Ok(days_from_civil(y, 1, 1) + o - 1);
    }
    let y = year.ok_or_else(|| arg_err("year is required"))?;
    let mo = int_field(m, "month")?.or(bm).unwrap_or(1);
    let d = int_field(m, "day")?.or(bd).unwrap_or(1);
    t::make_date(y, mo, d).ok_or_else(|| arg_err("invalid date"))
}

fn time_from_fields(m: &Fields, base: Option<i64>) -> Result<i64> {
    let (bh, bmin, bs, bn) = base.map_or((None, None, None, None), |n| {
        (
            Some(n / (3600 * NANOS_SEC)),
            Some(n / (60 * NANOS_SEC) % 60),
            Some(n / NANOS_SEC % 60),
            Some(n % NANOS_SEC),
        )
    });
    let h = int_field(m, "hour")?.or(bh).unwrap_or(0);
    let mi = int_field(m, "minute")?.or(bmin).unwrap_or(0);
    let s = int_field(m, "second")?.or(bs).unwrap_or(0);
    let ms = int_field(m, "millisecond")?;
    let us = int_field(m, "microsecond")?;
    let ns = int_field(m, "nanosecond")?;
    // Each sub-second field replaces its own part of the base value: milliseconds, then the
    // microseconds within the millisecond, then the nanoseconds within the microsecond.
    let base_n = bn.unwrap_or(0);
    let nanos = ms.unwrap_or(base_n / 1_000_000) * 1_000_000
        + us.unwrap_or(base_n % 1_000_000 / 1000) * 1000
        + ns.unwrap_or(base_n % 1000);
    if !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..60).contains(&s)
        || !(0..1_000_000_000).contains(&nanos)
    {
        return Err(arg_err("time component out of range"));
    }
    Ok(((h * 60 + mi) * 60 + s) * NANOS_SEC + nanos)
}

fn current(kind: Kind) -> Temporal {
    let (days, nanos) = now_parts();
    match kind {
        Kind::Date => Temporal::Date { days },
        Kind::LocalTime => Temporal::LocalTime { nanos },
        Kind::Time => Temporal::Time { nanos, offset: 0 },
        Kind::LocalDateTime => Temporal::LocalDateTime { days, nanos },
        Kind::DateTime => Temporal::DateTime {
            days,
            nanos,
            offset: 0,
            zone: None,
        },
    }
}

fn shift_to_offset(days: i64, nanos: i64, from: i32, to: i32) -> (i64, i64) {
    let total = i128::from(days) * i128::from(NANOS_DAY)
        + i128::from(nanos)
        + i128::from(to - from) * i128::from(NANOS_SEC);
    (
        total.div_euclid(i128::from(NANOS_DAY)) as i64,
        total.rem_euclid(i128::from(NANOS_DAY)) as i64,
    )
}

fn build(
    kind: Kind,
    days: Option<i64>,
    nanos: Option<i64>,
    offset: Option<i32>,
    zone: Option<Arc<str>>,
) -> Result<Temporal> {
    let (d, n) = (days.unwrap_or(0), nanos.unwrap_or(0));
    Ok(match kind {
        Kind::Date => Temporal::Date {
            days: days.ok_or_else(|| arg_err("no date"))?,
        },
        Kind::LocalTime => Temporal::LocalTime {
            nanos: nanos.ok_or_else(|| arg_err("no time"))?,
        },
        Kind::Time => Temporal::Time {
            nanos: nanos.ok_or_else(|| arg_err("no time"))?,
            offset: offset.unwrap_or(0),
        },
        Kind::LocalDateTime => Temporal::LocalDateTime {
            days: days.ok_or_else(|| arg_err("no date"))?,
            nanos: n,
        },
        Kind::DateTime => Temporal::DateTime {
            days: days.ok_or_else(|| arg_err("no date"))?,
            nanos: n,
            offset: offset.unwrap_or(0),
            zone,
        },
    })
    .inspect(|_v| {
        let _ = d;
    })
}

fn from_string(kind: Kind, s: &str) -> Result<Temporal> {
    let bad = || {
        arg_err(format!(
            "cannot parse `{s}` as {}",
            match kind {
                Kind::Date => "a date",
                Kind::LocalTime => "a local time",
                Kind::Time => "a time",
                Kind::LocalDateTime => "a local datetime",
                Kind::DateTime => "a datetime",
            }
        ))
    };
    match kind {
        Kind::Date => Ok(Temporal::Date {
            days: t::parse_date(s).ok_or_else(bad)?,
        }),
        Kind::LocalTime => {
            let p = t::parse_time(s).ok_or_else(bad)?;
            Ok(Temporal::LocalTime { nanos: p.nanos })
        }
        Kind::Time => {
            let p = t::parse_time(s).ok_or_else(bad)?;
            Ok(Temporal::Time {
                nanos: p.nanos,
                offset: p.offset.unwrap_or(0),
            })
        }
        Kind::LocalDateTime => {
            let (d, p) = t::parse_datetime(s).ok_or_else(bad)?;
            Ok(Temporal::LocalDateTime {
                days: d,
                nanos: p.nanos,
            })
        }
        Kind::DateTime => {
            let (d, p) = t::parse_datetime(s).ok_or_else(bad)?;
            match (&p.zone, p.offset) {
                (Some(z), None) => {
                    parse_zone(z)?;
                    let off = offset_for_local(z, d, p.nanos)?;
                    Ok(Temporal::DateTime {
                        days: d,
                        nanos: p.nanos,
                        offset: off,
                        zone: p.zone,
                    })
                }
                (Some(z), Some(_)) => {
                    parse_zone(z)?;
                    Ok(Temporal::DateTime {
                        days: d,
                        nanos: p.nanos,
                        offset: p.offset.unwrap_or(0),
                        zone: p.zone,
                    })
                }
                _ => Ok(Temporal::DateTime {
                    days: d,
                    nanos: p.nanos,
                    offset: p.offset.unwrap_or(0),
                    zone: None,
                }),
            }
        }
    }
}

fn from_map(kind: Kind, m: &Fields) -> Result<Temporal> {
    let get_t = |k: &str| -> Result<Option<Temporal>> {
        match m.get(k) {
            None | Some(Val::Null) => Ok(None),
            Some(Val::Temporal(t)) => Ok(Some((**t).clone())),
            Some(o) => Err(Error::type_error(format!(
                "{k} must be a temporal value, got {}",
                o.type_name()
            ))),
        }
    };
    let base_dt = get_t("datetime")?;
    let base_date = get_t("date")?.or(base_dt.clone());
    let base_time = get_t("time")?.or(base_dt.clone());
    let (bd, bt) = (
        base_date.as_ref().map(parts_of),
        base_time.as_ref().map(parts_of),
    );
    let tz = match m.get("timezone") {
        None | Some(Val::Null) => None,
        Some(Val::Str(s)) => Some(parse_zone(s)?),
        Some(o) => {
            return Err(Error::type_error(format!(
                "timezone must be a string, got {}",
                o.type_name()
            )));
        }
    };
    let base_off = bt
        .as_ref()
        .and_then(|p| p.offset)
        .or(bd.as_ref().and_then(|p| p.offset));
    let base_zone = bt.as_ref().and_then(|p| p.zone.clone());

    let days = match kind {
        Kind::LocalTime | Kind::Time => None,
        _ => {
            let b = bd.as_ref().and_then(|p| p.days);
            let has_date_fields = [
                "year",
                "month",
                "day",
                "week",
                "quarter",
                "ordinalDay",
                "dayOfWeek",
                "dayOfQuarter",
            ]
            .iter()
            .any(|k| m.contains_key(*k));
            if b.is_some() && !has_date_fields {
                b
            } else {
                Some(date_from_fields(m, b)?)
            }
        }
    };
    let nanos = match kind {
        Kind::Date => None,
        _ => {
            let b = bt.as_ref().and_then(|p| p.nanos);
            Some(time_from_fields(m, b)?)
        }
    };
    let mut offset = None;
    let mut zone = None;
    if matches!(kind, Kind::Time | Kind::DateTime) {
        let pure_copy = !m.contains_key("__noshift")
            && bt.as_ref().is_some_and(|p| p.nanos.is_some())
            && !m.contains_key("hour")
            && !m.contains_key("minute")
            && !m.contains_key("second")
            && !m.contains_key("nanosecond")
            && !m.contains_key("millisecond")
            && !m.contains_key("microsecond");
        match &tz {
            Some(Zone::Fixed(to)) => {
                let (mut d, mut n) = (days, nanos);
                if let (Some(from), true, Some(dd), Some(nn)) = (base_off, pure_copy, days, nanos) {
                    let (nd, nn) = shift_to_offset(dd, nn, from, *to);
                    d = Some(nd);
                    n = Some(nn);
                }
                let d = if kind == Kind::DateTime { d } else { days };
                return build(kind, d, n, Some(*to), None);
            }
            Some(Zone::Named(name)) => {
                let (mut d, mut n) = (days, nanos);
                let local = (d.unwrap_or(0), n.unwrap_or(0));
                let off = if let (Some(from), true) = (base_off, pure_copy) {
                    let (ud, un) = shift_to_offset(local.0, local.1, from, 0);
                    let off = offset_for_utc(name, ud, un)?;
                    let (nd, nn) = shift_to_offset(ud, un, 0, off);
                    d = Some(nd);
                    n = Some(nn);
                    off
                } else {
                    offset_for_local(name, local.0, local.1)?
                };
                return build(kind, d, n, Some(off), Some(name.clone()));
            }
            None => {
                zone = base_zone.clone();
                offset = Some(match (&zone, days, nanos) {
                    (Some(z), Some(d), Some(n)) if !pure_copy || base_off.is_none() => {
                        offset_for_local(z, d, n)?
                    }
                    _ => base_off.unwrap_or(0),
                });
            }
        }
    }
    build(kind, days, nanos, offset, zone)
}

fn convert(kind: Kind, v: &Temporal) -> Result<Temporal> {
    let p = parts_of(v);
    let days = p.days;
    let nanos = p.nanos;
    Ok(match kind {
        Kind::Date => Temporal::Date {
            days: days.ok_or_else(|| arg_err("value has no date"))?,
        },
        Kind::LocalTime => Temporal::LocalTime {
            nanos: nanos.ok_or_else(|| arg_err("value has no time"))?,
        },
        Kind::Time => Temporal::Time {
            nanos: nanos.ok_or_else(|| arg_err("value has no time"))?,
            offset: p.offset.unwrap_or(0),
        },
        Kind::LocalDateTime => Temporal::LocalDateTime {
            days: days.ok_or_else(|| arg_err("value has no date"))?,
            nanos: nanos.unwrap_or(0),
        },
        Kind::DateTime => Temporal::DateTime {
            days: days.ok_or_else(|| arg_err("value has no date"))?,
            nanos: nanos.unwrap_or(0),
            offset: p.offset.unwrap_or(0),
            zone: p.zone,
        },
    })
}

fn duration_from_map(m: &Fields) -> Result<Duration> {
    let f = |k: &str| -> Result<f64> {
        match m.get(k) {
            None | Some(Val::Null) => Ok(0.0),
            Some(Val::Int(i)) => Ok(*i as f64),
            Some(Val::Float(x)) => Ok(*x),
            Some(o) => Err(Error::type_error(format!(
                "duration {k} must be a number, got {}",
                o.type_name()
            ))),
        }
    };
    for k in m.keys() {
        if ![
            "years",
            "quarters",
            "months",
            "weeks",
            "days",
            "hours",
            "minutes",
            "seconds",
            "milliseconds",
            "microseconds",
            "nanoseconds",
        ]
        .contains(&k.as_str())
        {
            return Err(arg_err(format!("unknown duration field `{k}`")));
        }
    }
    let months_f = f("years")? * 12.0 + f("quarters")? * 3.0 + f("months")?;
    let months = months_f.trunc();
    let days_f = f("weeks")? * 7.0 + f("days")? + (months_f - months) * 30.436875;
    let days = days_f.trunc();
    let secs_nanos = (days_f - days) * 86_400.0 * 1e9
        + f("hours")? * 3600.0 * 1e9
        + f("minutes")? * 60.0 * 1e9
        + f("seconds")? * 1e9
        + f("milliseconds")? * 1e6
        + f("microseconds")? * 1e3
        + f("nanoseconds")?;
    let total = secs_nanos.round() as i128;
    Ok(Duration {
        months: months as i64,
        days: days as i64,
        seconds: total.div_euclid(1_000_000_000) as i64,
        nanos: total.rem_euclid(1_000_000_000) as i64,
    })
}

fn temporal_of<'a>(v: &'a Val, what: &str) -> Result<&'a Temporal> {
    match v {
        Val::Temporal(t) => Ok(t),
        other => Err(Error::type_error(format!(
            "{what} expects a temporal value, got {}",
            other.type_name()
        ))),
    }
}

fn unit_str(v: &Val) -> Result<&str> {
    match v {
        Val::Str(s) => Ok(s),
        o => Err(Error::type_error(format!(
            "truncation unit must be a string, got {}",
            o.type_name()
        ))),
    }
}

fn truncate_days(unit: &str, days: i64) -> Result<i64> {
    let (y, m, _) = civil_from_days(days);
    Ok(match unit.to_lowercase().as_str() {
        "millennium" => days_from_civil(y.div_euclid(1000) * 1000, 1, 1),
        "century" => days_from_civil(y.div_euclid(100) * 100, 1, 1),
        "decade" => days_from_civil(y.div_euclid(10) * 10, 1, 1),
        "year" => days_from_civil(y, 1, 1),
        "weekyear" => iso_week1_monday(iso_week(days).0),
        "quarter" => days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
        "month" => days_from_civil(y, m, 1),
        "week" => days - (weekday(days) - 1),
        "day" | "hour" | "minute" | "second" | "millisecond" | "microsecond" => days,
        other => return Err(arg_err(format!("unknown truncation unit `{other}`"))),
    })
}

fn truncate_nanos(unit: &str, n: i64) -> Result<i64> {
    Ok(match unit.to_lowercase().as_str() {
        "hour" => n / (3600 * NANOS_SEC) * 3600 * NANOS_SEC,
        "minute" => n / (60 * NANOS_SEC) * 60 * NANOS_SEC,
        "second" => n / NANOS_SEC * NANOS_SEC,
        "millisecond" => n / 1_000_000 * 1_000_000,
        "microsecond" => n / 1000 * 1000,
        "day" | "week" | "month" | "quarter" | "year" | "decade" | "century" | "millennium"
        | "weekyear" => 0,
        other => return Err(arg_err(format!("unknown truncation unit `{other}`"))),
    })
}

fn truncate(kind: Kind, unit: &str, v: &Temporal, extra: Option<&Fields>) -> Result<Temporal> {
    let p = parts_of(v);
    let date_units = [
        "millennium",
        "century",
        "decade",
        "year",
        "weekyear",
        "quarter",
        "month",
        "week",
        "day",
    ];
    let is_date_unit = date_units.contains(&unit.to_lowercase().as_str());
    if matches!(kind, Kind::LocalTime | Kind::Time) && is_date_unit && unit.to_lowercase() != "day"
    {
        return Err(arg_err(format!("cannot truncate a time to `{unit}`")));
    }
    let days = match (kind, p.days) {
        (Kind::LocalTime | Kind::Time, _) => None,
        (_, Some(d)) => Some(truncate_days(unit, d)?),
        (_, None) => return Err(arg_err("value has no date")),
    };
    let nanos = match kind {
        Kind::Date => None,
        _ => Some(truncate_nanos(unit, p.nanos.unwrap_or(0))?),
    };
    let mut out = rezone(build(kind, days, nanos, p.offset, p.zone)?)?;
    if let Some(m) = extra
        && !m.is_empty()
    {
        let mut fields = m.clone();
        fields.insert("__noshift".into(), Val::Bool(true));
        // Apply overrides on top of the truncated value.
        let base = Val::temporal(out.clone());
        fields.insert(
            if matches!(kind, Kind::Date) {
                "date".into()
            } else {
                "datetime".into()
            },
            base.clone(),
        );
        if matches!(kind, Kind::LocalTime | Kind::Time) {
            fields.remove("datetime");
            fields.insert("time".into(), base);
        }
        out = from_map(kind, &fields)?;
    }
    Ok(out)
}

pub(crate) fn call(name: &str, args: &[Val]) -> Result<Val> {
    let kind = kind_of(name);
    let suffix = name.split_once('.').map(|(_, s)| s);
    if let Some(kind) = kind {
        match suffix {
            Some("truncate") => {
                let unit = unit_str(&args[0])?;
                if args[1].is_null() {
                    return Ok(Val::Null);
                }
                let v = temporal_of(&args[1], "truncate")?;
                let extra = match args.get(2) {
                    Some(Val::Map(m)) => Some((**m).clone()),
                    _ => None,
                };
                return Ok(Val::temporal(truncate(kind, unit, v, extra.as_ref())?));
            }
            Some("fromepoch") => {
                let (Val::Int(s), Val::Int(n)) = (&args[0], &args[1]) else {
                    return Err(Error::type_error("datetime.fromepoch expects integers"));
                };
                let total = i128::from(*s) * i128::from(NANOS_SEC) + i128::from(*n);
                return Ok(Val::temporal(Temporal::DateTime {
                    days: total.div_euclid(i128::from(NANOS_DAY)) as i64,
                    nanos: total.rem_euclid(i128::from(NANOS_DAY)) as i64,
                    offset: 0,
                    zone: None,
                }));
            }
            Some("fromepochmillis") => {
                let Val::Int(ms) = &args[0] else {
                    return Err(Error::type_error(
                        "datetime.fromepochmillis expects an integer",
                    ));
                };
                let total = i128::from(*ms) * 1_000_000;
                return Ok(Val::temporal(Temporal::DateTime {
                    days: total.div_euclid(i128::from(NANOS_DAY)) as i64,
                    nanos: total.rem_euclid(i128::from(NANOS_DAY)) as i64,
                    offset: 0,
                    zone: None,
                }));
            }
            _ => {}
        }
        return Ok(match args.first() {
            None => Val::temporal(current(kind)),
            Some(Val::Null) => Val::Null,
            Some(Val::Str(s)) => Val::temporal(from_string(kind, s)?),
            Some(Val::Map(m)) => Val::temporal(from_map(kind, m)?),
            Some(Val::Temporal(v)) => Val::temporal(convert(kind, v)?),
            Some(o) => {
                return Err(Error::type_error(format!(
                    "{name}() does not accept a {}",
                    o.type_name()
                )));
            }
        });
    }
    // duration and duration.*
    match suffix {
        None => Ok(match &args[0] {
            Val::Null => Val::Null,
            Val::Str(s) => Val::temporal(Temporal::Duration(
                t::parse_duration(s)
                    .ok_or_else(|| arg_err(format!("cannot parse `{s}` as a duration")))?,
            )),
            Val::Map(m) => Val::temporal(Temporal::Duration(duration_from_map(m)?)),
            o => {
                return Err(Error::type_error(format!(
                    "duration() does not accept a {}",
                    o.type_name()
                )));
            }
        }),
        Some(op) => {
            if args.iter().any(Val::is_null) {
                return Ok(Val::Null);
            }
            let (a, b) = (temporal_of(&args[0], name)?, temporal_of(&args[1], name)?);
            Ok(Val::temporal(Temporal::Duration(between(op, a, b)?)))
        }
    }
}

fn split_months(a: &Temporal, b: &Temporal) -> (i64, Temporal) {
    // Whole months from a to b, and a advanced by them.
    let (pa, pb) = (parts_of(a), parts_of(b));
    let (Some(da), Some(db)) = (pa.days, pb.days) else {
        return (0, a.clone());
    };
    let (ya, ma, dya) = civil_from_days(da);
    let (yb, mb, dyb) = civil_from_days(db);
    let mut months = (yb - ya) * 12 + (mb - ma);
    let ta = pa.nanos.unwrap_or(0);
    let tb = pb.nanos.unwrap_or(0);
    let after = |d: i64, n: i64| (d, n);
    if months > 0 && after(dyb, tb) < after(dya, ta) {
        months -= 1;
    } else if months < 0 && after(dyb, tb) > after(dya, ta) {
        months += 1;
    }
    (
        months,
        add_duration_signed(
            a,
            &Duration {
                months,
                days: 0,
                seconds: 0,
                nanos: 0,
            },
            1,
        )
        .unwrap_or_else(|_| a.clone()),
    )
}

fn instant_parts(v: &Temporal, other_offset: Option<i32>) -> (i64, i64) {
    let p = parts_of(v);
    let d = p.days.unwrap_or(0);
    let n = p.nanos.unwrap_or(0);
    match (p.offset, other_offset) {
        (Some(o), _) => shift_to_offset(d, n, o, 0),
        (None, _) => (d, n),
    }
}

fn between(op: &str, a: &Temporal, b: &Temporal) -> Result<Duration> {
    let (pa, pb) = (parts_of(a), parts_of(b));
    // Time-of-day only values compare on a shared day; mixed kinds borrow the missing side.
    let has_date = pa.days.is_some() && pb.days.is_some();
    let both_off = pa.offset.is_some() || pb.offset.is_some();
    let mut a2 = a.clone();
    let mut b2 = b.clone();
    if let Some(days) = pa.days.filter(|_| pb.days.is_none()) {
        let n = pb.nanos.unwrap_or(0);

        b2 = Temporal::LocalDateTime { days, nanos: n };

        if let Some(o) = pb.offset {
            b2 = Temporal::DateTime {
                days,
                nanos: n,
                offset: o,
                zone: None,
            };
        }
    } else if let Some(days) = pb.days.filter(|_| pa.days.is_none()) {
        let n = pa.nanos.unwrap_or(0);

        a2 = Temporal::LocalDateTime { days, nanos: n };

        if let Some(o) = pa.offset {
            a2 = Temporal::DateTime {
                days,
                nanos: n,
                offset: o,
                zone: None,
            };
        }
    }
    let _ = (has_date, both_off);
    let oa = parts_of(&a2).offset;
    let ob = parts_of(&b2).offset;
    let default_off = oa.or(ob);
    let norm = |v: &Temporal, o: Option<i32>| -> (i64, i64) {
        let p = parts_of(v);
        match (p.offset, default_off) {
            (Some(x), _) => shift_to_offset(p.days.unwrap_or(0), p.nanos.unwrap_or(0), x, 0),
            (None, Some(d)) => shift_to_offset(p.days.unwrap_or(0), p.nanos.unwrap_or(0), d, 0),
            (None, None) => (p.days.unwrap_or(0), p.nanos.unwrap_or(0)),
        }
        .pipe_unused(o)
    };
    let (da, na) = norm(&a2, oa);
    let (db, nb) = norm(&b2, ob);
    let total_nanos = i128::from(db - da) * i128::from(NANOS_DAY) + i128::from(nb - na);
    let secs = |tn: i128| {
        (
            tn.div_euclid(1_000_000_000) as i64,
            tn.rem_euclid(1_000_000_000) as i64,
        )
    };
    match op {
        "inseconds" => {
            let (s, n) = secs(total_nanos);
            Ok(Duration {
                months: 0,
                days: 0,
                seconds: s,
                nanos: n,
            })
        }
        "indays" => {
            let days = (i128::from(db - da)
                + if nb < na && db > da {
                    -1
                } else if nb > na && db < da {
                    1
                } else {
                    0
                }) as i64;
            Ok(Duration {
                months: 0,
                days,
                seconds: 0,
                nanos: 0,
            })
        }
        "inmonths" => {
            let (months, _) = split_months(&a2, &b2);
            Ok(Duration {
                months,
                days: 0,
                seconds: 0,
                nanos: 0,
            })
        }
        _ => {
            // between: months, then days, then the time remainder.
            let (months, mid) = split_months(&a2, &b2);
            let (md, mn) = instant_parts(&mid, default_off);
            let (md, mn) =
                if let Some(off) = default_off.filter(|_| parts_of(&mid).offset.is_none()) {
                    shift_to_offset(
                        parts_of(&mid).days.unwrap_or(0),
                        parts_of(&mid).nanos.unwrap_or(0),
                        off,
                        0,
                    )
                } else {
                    (md, mn)
                };
            let rem = i128::from(db - md) * i128::from(NANOS_DAY) + i128::from(nb - mn);
            let days = if pa.days.is_some() || pb.days.is_some() {
                (rem / i128::from(NANOS_DAY)) as i64
            } else {
                0
            };
            let rem = rem - i128::from(days) * i128::from(NANOS_DAY);
            let (s, n) = secs(rem);
            Ok(Duration {
                months,
                days,
                seconds: s,
                nanos: n,
            })
        }
    }
}

trait PipeUnused: Sized {
    fn pipe_unused<T>(self, _t: T) -> Self {
        self
    }
}
impl PipeUnused for (i64, i64) {}

fn add_months(days: i64, months: i64) -> i64 {
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    days_from_civil(ny, nm, d.min(days_in_month(ny, nm)))
}

/// `v + sign * dur`.
pub(crate) fn add_duration_signed(v: &Temporal, dur: &Duration, sign: i64) -> Result<Temporal> {
    let dur = Duration {
        months: dur.months * sign,
        days: dur.days * sign,
        seconds: dur.seconds * sign,
        nanos: dur.nanos * sign,
    }
    .normalized();
    let time_total = i128::from(dur.seconds) * i128::from(NANOS_SEC) + i128::from(dur.nanos);
    Ok(match v {
        Temporal::Date { days } => {
            let d = add_months(*days, dur.months) + dur.days;
            let extra = (time_total.div_euclid(i128::from(NANOS_DAY))) as i64;
            Temporal::Date { days: d + extra }
        }
        Temporal::LocalTime { nanos } => Temporal::LocalTime {
            nanos: (i128::from(*nanos) + time_total).rem_euclid(i128::from(NANOS_DAY)) as i64,
        },
        Temporal::Time { nanos, offset } => Temporal::Time {
            nanos: (i128::from(*nanos) + time_total).rem_euclid(i128::from(NANOS_DAY)) as i64,
            offset: *offset,
        },
        Temporal::LocalDateTime { days, nanos } => {
            let d = add_months(*days, dur.months) + dur.days;
            let total = i128::from(d) * i128::from(NANOS_DAY) + i128::from(*nanos) + time_total;
            Temporal::LocalDateTime {
                days: total.div_euclid(i128::from(NANOS_DAY)) as i64,
                nanos: total.rem_euclid(i128::from(NANOS_DAY)) as i64,
            }
        }
        Temporal::DateTime {
            days,
            nanos,
            offset,
            zone,
        } => {
            let d = add_months(*days, dur.months) + dur.days;
            let total = i128::from(d) * i128::from(NANOS_DAY) + i128::from(*nanos) + time_total;
            Temporal::DateTime {
                days: total.div_euclid(i128::from(NANOS_DAY)) as i64,
                nanos: total.rem_euclid(i128::from(NANOS_DAY)) as i64,
                offset: *offset,
                zone: zone.clone(),
            }
        }
        Temporal::Duration(d) => Temporal::Duration(d.add(dur)),
    })
}

/// Temporal arithmetic for `+`, `-`, `*` and `/`; `None` if the operands are not temporal.
pub(crate) fn arithmetic(op: &str, l: &Val, r: &Val) -> Option<Result<Val>> {
    let tv = |v: &Temporal| Val::temporal(v.clone());
    match (op, l, r) {
        ("+", Val::Temporal(a), Val::Temporal(b)) => match (&**a, &**b) {
            (Temporal::Duration(x), Temporal::Duration(y)) => {
                Some(Ok(Val::temporal(Temporal::Duration(x.add(*y)))))
            }
            (v, Temporal::Duration(d)) | (Temporal::Duration(d), v) => Some(
                add_duration_signed(v, d, 1)
                    .and_then(rezone)
                    .map(Val::temporal),
            ),
            _ => Some(Err(Error::type_error(
                "InvalidArgumentType: cannot add these temporal values",
            ))),
        },
        ("-", Val::Temporal(a), Val::Temporal(b)) => match (&**a, &**b) {
            (Temporal::Duration(x), Temporal::Duration(y)) => {
                Some(Ok(Val::temporal(Temporal::Duration(x.add(y.neg())))))
            }
            (v, Temporal::Duration(d)) => Some(
                add_duration_signed(v, d, -1)
                    .and_then(rezone)
                    .map(Val::temporal),
            ),
            _ => Some(Err(Error::type_error(
                "InvalidArgumentType: cannot subtract these temporal values",
            ))),
        },
        ("*", Val::Temporal(a), n @ (Val::Int(_) | Val::Float(_)))
        | ("*", n @ (Val::Int(_) | Val::Float(_)), Val::Temporal(a)) => {
            let k = match n {
                Val::Int(i) => *i as f64,
                Val::Float(x) => *x,
                _ => 0.0,
            };
            match &**a {
                Temporal::Duration(d) => Some(Ok(Val::temporal(Temporal::Duration(d.mul(k))))),
                other => Some(Ok(tv(other)).and_then(|_| {
                    Err(Error::type_error(
                        "InvalidArgumentType: cannot multiply a point in time",
                    ))
                })),
            }
        }
        ("/", Val::Temporal(a), n @ (Val::Int(_) | Val::Float(_))) => {
            let k = match n {
                Val::Int(i) => *i as f64,
                Val::Float(x) => *x,
                _ => 1.0,
            };
            match &**a {
                Temporal::Duration(d) => {
                    Some(Ok(Val::temporal(Temporal::Duration(d.mul(1.0 / k)))))
                }
                _ => Some(Err(Error::type_error(
                    "InvalidArgumentType: cannot divide a point in time",
                ))),
            }
        }
        _ => None,
    }
}

/// A component of a temporal value or point, for `value.component`.
pub(crate) fn component(v: &Val, key: &str) -> Result<Val> {
    match v {
        Val::Point(p) => Ok(match key {
            "x" | "longitude" if key == "x" || p.is_geographic() => Val::Float(p.x),
            "y" | "latitude" if key == "y" || p.is_geographic() => Val::Float(p.y),
            "z" | "height" if p.z.is_some() && (key == "z" || p.is_geographic()) => {
                Val::Float(p.z.unwrap())
            }
            "srid" => Val::Int(i64::from(p.srid)),
            "crs" => Val::str(match p.srid {
                4326 => "wgs-84",
                4979 => "wgs-84-3d",
                9157 => "cartesian-3d",
                _ => "cartesian",
            }),
            _ => Val::Null,
        }),
        Val::Temporal(tv) => component_of(tv, key),
        _ => Ok(Val::Null),
    }
}

fn component_of(v: &Temporal, key: &str) -> Result<Val> {
    let p = parts_of(v);
    let date = |f: &dyn Fn(i64) -> Option<i64>| p.days.and_then(f).map_or(Val::Null, Val::Int);
    let time = |f: &dyn Fn(i64) -> i64| p.nanos.map_or(Val::Null, |n| Val::Int(f(n)));
    if let Temporal::Duration(d) = v {
        let d = d.normalized();
        let total_secs = d.seconds;
        return Ok(Val::Int(match key {
            "years" => d.months / 12,
            "quarters" => d.months / 3,
            "months" => d.months,
            "weeks" => d.days / 7,
            "days" => d.days,
            "hours" => total_secs / 3600,
            "minutes" => total_secs / 60,
            "seconds" => total_secs,
            "milliseconds" => total_secs * 1000 + d.nanos / 1_000_000,
            "microseconds" => total_secs * 1_000_000 + d.nanos / 1000,
            "nanoseconds" => total_secs * 1_000_000_000 + d.nanos,
            "quartersofyear" => (d.months % 12) / 3,
            "monthsofquarter" => d.months % 3,
            "monthsofyear" => d.months % 12,
            "daysofweek" => d.days % 7,
            "minutesofhour" => (total_secs / 60) % 60,
            "secondsofminute" => total_secs % 60,
            "millisecondsofsecond" => d.nanos / 1_000_000,
            "microsecondsofsecond" => d.nanos / 1000,
            "nanosecondsofsecond" => d.nanos,
            _ => return Ok(Val::Null),
        }));
    }
    Ok(match key {
        "year" => date(&|d| Some(civil_from_days(d).0)),
        "quarter" => date(&|d| Some((civil_from_days(d).1 - 1) / 3 + 1)),
        "month" => date(&|d| Some(civil_from_days(d).1)),
        "week" => date(&|d| Some(iso_week(d).1)),
        "weekyear" => date(&|d| Some(iso_week(d).0)),
        "day" => date(&|d| Some(civil_from_days(d).2)),
        "dayofweek" | "weekday" => date(&|d| Some(weekday(d))),
        "ordinalday" => date(&|d| Some(d - days_from_civil(civil_from_days(d).0, 1, 1) + 1)),
        "dayofquarter" => date(&|d| {
            let (y, m, _) = civil_from_days(d);
            Some(d - days_from_civil(y, (m - 1) / 3 * 3 + 1, 1) + 1)
        }),
        "hour" => time(&|n| n / (3600 * NANOS_SEC)),
        "minute" => time(&|n| n / (60 * NANOS_SEC) % 60),
        "second" => time(&|n| n / NANOS_SEC % 60),
        "millisecond" => time(&|n| n % NANOS_SEC / 1_000_000),
        "microsecond" => time(&|n| n % NANOS_SEC / 1000),
        "nanosecond" => time(&|n| n % NANOS_SEC),
        "timezone" => match (&p.zone, p.offset) {
            (Some(z), _) => Val::Str(z.clone()),
            (None, Some(o)) => {
                let s = Temporal::Time {
                    nanos: 0,
                    offset: o,
                }
                .to_string();
                Val::str(s.trim_start_matches("00:00"))
            }
            _ => Val::Null,
        },
        "offset" => match p.offset {
            Some(o) => {
                let s = Temporal::Time {
                    nanos: 0,
                    offset: o,
                }
                .to_string();
                Val::str(s.trim_start_matches("00:00"))
            }
            None => Val::Null,
        },
        "offsetminutes" => p.offset.map_or(Val::Null, |o| Val::Int(i64::from(o / 60))),
        "offsetseconds" => p.offset.map_or(Val::Null, |o| Val::Int(i64::from(o))),
        "epochseconds" => match (p.days, p.nanos, p.offset) {
            (Some(d), Some(n), Some(o)) => {
                let (dd, nn) = shift_to_offset(d, n, o, 0);
                Val::Int(dd * 86_400 + nn / NANOS_SEC)
            }
            _ => Val::Null,
        },
        "epochmillis" => match (p.days, p.nanos, p.offset) {
            (Some(d), Some(n), Some(o)) => {
                let (dd, nn) = shift_to_offset(d, n, o, 0);
                Val::Int(dd * 86_400_000 + nn / 1_000_000)
            }
            _ => Val::Null,
        },
        _ => Val::Null,
    })
}

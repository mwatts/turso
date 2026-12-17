//! ISO-8601 temporal parsing, map constructors, timezone resolution, and rendering.

use chrono::{Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde_json::Value as JsonValue;
use turso_core::{Numeric, Result, Value};
use turso_pg_tz::Zone;

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION};

use super::Temporal;

pub(super) fn parse_temporal_kind(kind: &str, raw: &str) -> Result<Temporal> {
    let kind_lc = kind.to_ascii_lowercase();
    let trimmed = raw.trim();
    // For explicit `localtime` / `time` parsing, try time-only parsing first so
    // compact 4-digit times like `2140` or `2140-02` are not mistaken for dates.
    if (kind_lc == "localtime" || kind_lc == "time") && !trimmed.contains('T') {
        if let Ok((time_str, offset_opt, _)) = split_time_and_zone(trimmed) {
            if let Ok(time) = parse_time(time_str) {
                return match kind_lc.as_str() {
                    "localtime" => Ok(Temporal::LocalTime(time)),
                    "time" => Ok(Temporal::OffsetTime {
                        time,
                        offset_secs: offset_opt.unwrap_or(0),
                    }),
                    _ => unreachable!(),
                };
            }
        }
    }
    let parsed = parse_temporal(raw)?;
    match (kind_lc.as_str(), parsed) {
        ("date", Temporal::Date(d)) => Ok(Temporal::Date(d)),
        ("date", Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::Date(dt.date()))
        }
        ("localtime", Temporal::LocalTime(t)) => Ok(Temporal::LocalTime(t)),
        ("localtime", Temporal::OffsetTime { time, .. }) => Ok(Temporal::LocalTime(time)),
        ("localtime", Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::LocalTime(dt.time()))
        }
        ("time", Temporal::OffsetTime { time, offset_secs }) => {
            Ok(Temporal::OffsetTime { time, offset_secs })
        }
        ("time", Temporal::LocalTime(time)) => Ok(Temporal::OffsetTime {
            time,
            offset_secs: 0,
        }),
        (
            "time",
            Temporal::ZonedDateTime {
                local, offset_secs, ..
            },
        ) => Ok(Temporal::OffsetTime {
            time: local.time(),
            offset_secs,
        }),
        ("time", Temporal::LocalDateTime(local)) => Ok(Temporal::OffsetTime {
            time: local.time(),
            offset_secs: 0,
        }),
        ("localdatetime", Temporal::LocalDateTime(dt))
        | ("localdatetime", Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::LocalDateTime(dt))
        }
        ("localdatetime", Temporal::Date(d)) => Ok(Temporal::LocalDateTime(NaiveDateTime::new(
            d,
            NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"),
        ))),
        (
            "datetime",
            Temporal::ZonedDateTime {
                local,
                offset_secs,
                zone_name,
            },
        ) => Ok(Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        }),
        ("datetime", Temporal::LocalDateTime(local)) => Ok(Temporal::ZonedDateTime {
            local,
            offset_secs: 0,
            zone_name: None,
        }),
        ("datetime", Temporal::Date(d)) => Ok(Temporal::ZonedDateTime {
            local: NaiveDateTime::new(d, NaiveTime::from_hms_opt(0, 0, 0).expect("midnight")),
            offset_secs: 0,
            zone_name: None,
        }),
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("cannot parse `{raw}` as `{kind}`"),
        )),
    }
}

pub(super) fn parse_temporal(raw: &str) -> Result<Temporal> {
    let trimmed = raw.trim();
    if let Some((date_str, rest)) = trimmed.split_once('T') {
        let date = parse_date(date_str)?;
        let (time_str, offset_opt, zone_opt) = split_time_and_zone(rest)?;
        let time = parse_time(time_str)?;
        let local = NaiveDateTime::new(date, time);
        if offset_opt.is_none() && zone_opt.is_none() {
            return Ok(Temporal::LocalDateTime(local));
        }
        let offset_secs = match (offset_opt, &zone_opt) {
            (Some(off), _) => off,
            (None, Some(name)) => resolve_zone(Some(name.as_str()), local)?.0,
            (None, None) => 0,
        };
        return Ok(Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name: zone_opt,
        });
    }
    if let Ok(date) = parse_date(trimmed) {
        return Ok(Temporal::Date(date));
    }
    let (time_str, offset_opt, _) = split_time_and_zone(trimmed)?;
    let time = parse_time(time_str)?;
    match offset_opt {
        Some(offset_secs) => Ok(Temporal::OffsetTime { time, offset_secs }),
        None => Ok(Temporal::LocalTime(time)),
    }
}

fn parse_date(text: &str) -> Result<NaiveDate> {
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(date);
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y%m%d") {
        return Ok(date);
    }
    // ISO week dates: YYYY-Www-D or YYYY-Www (or compact YYYYWwwD / YYYYWww)
    if let Some((y_part, w_part)) = text.split_once("-W").or_else(|| text.split_once('W')) {
        if let Ok(year) = y_part.parse::<i32>() {
            let (week_str, dow_opt) = match w_part.split_once('-') {
                Some((w, d)) => (w, Some(d)),
                None if w_part.len() == 3 => (&w_part[..2], Some(&w_part[2..])),
                None => (w_part, None),
            };
            if let Ok(week) = week_str.parse::<u32>() {
                let dow = match dow_opt {
                    Some(d) => d.parse::<u32>().ok().and_then(weekday_from_monday_one),
                    None => Some(chrono::Weekday::Mon),
                };
                if let Some(wd) = dow {
                    if let Some(date) = NaiveDate::from_isoywd_opt(year, week, wd) {
                        return Ok(date);
                    }
                }
            }
        }
    }
    // Ordinal dates: YYYY-DDD
    if let Some((y_part, ddd)) = text.split_once('-') {
        if ddd.len() == 3 {
            if let (Ok(year), Ok(ord)) = (y_part.parse::<i32>(), ddd.parse::<u32>()) {
                if let Some(date) = NaiveDate::from_yo_opt(year, ord) {
                    return Ok(date);
                }
            }
        } else if !ddd.contains('-') {
            // Year-month: YYYY-MM
            if let (Ok(year), Ok(month)) = (y_part.parse::<i32>(), ddd.parse::<u32>()) {
                if let Some(date) = NaiveDate::from_ymd_opt(year, month, 1) {
                    return Ok(date);
                }
            }
        }
    }
    // Compact ordinal date: YYYYDDD (7 digits)
    if text.len() == 7 && text.bytes().all(|b| b.is_ascii_digit()) {
        if let (Ok(year), Ok(ord)) = (text[..4].parse::<i32>(), text[4..].parse::<u32>()) {
            if let Some(date) = NaiveDate::from_yo_opt(year, ord) {
                return Ok(date);
            }
        }
    }
    // Compact year-month: YYYYMM (6 digits)
    if text.len() == 6 && text.bytes().all(|b| b.is_ascii_digit()) {
        if let (Ok(year), Ok(month)) = (text[..4].parse::<i32>(), text[4..].parse::<u32>()) {
            if let Some(date) = NaiveDate::from_ymd_opt(year, month, 1) {
                return Ok(date);
            }
        }
    }
    // Year-only: YYYY
    if text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(year) = text.parse::<i32>() {
            if let Some(date) = NaiveDate::from_ymd_opt(year, 1, 1) {
                return Ok(date);
            }
        }
    }
    Err(cypher_limbo_error(
        STATUS_DATA_EXCEPTION,
        format!("invalid date `{text}`"),
    ))
}

fn parse_time(text: &str) -> Result<NaiveTime> {
    let norm = if text.contains(',') {
        std::borrow::Cow::Owned(text.replace(',', "."))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let s = norm.as_ref();
    for fmt in [
        "%H:%M:%S%.f",
        "%H:%M:%S",
        "%H:%M",
        "%H%M%S%.f",
        "%H%M%S",
        "%H%M",
    ] {
        if let Ok(time) = NaiveTime::parse_from_str(s, fmt) {
            return Ok(time);
        }
    }
    // Compact hour-only ISO-8601 time: `HH` (e.g. `22` -> `22:00:00`).
    if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(hour) = s.parse::<u32>() {
            if let Some(time) = NaiveTime::from_hms_opt(hour, 0, 0) {
                return Ok(time);
            }
        }
    }
    Err(cypher_limbo_error(
        STATUS_DATA_EXCEPTION,
        format!("invalid time `{text}`"),
    ))
}

fn split_time_and_zone(text: &str) -> Result<(&str, Option<i32>, Option<String>)> {
    let (without_bracket, zone_name) = if let Some(open) = text.find('[') {
        let close = text.rfind(']').ok_or_else(|| {
            cypher_limbo_error(STATUS_DATA_EXCEPTION, "unterminated timezone bracket")
        })?;
        let name = text[open + 1..close].to_owned();
        (&text[..open], Some(name))
    } else {
        (text, None)
    };
    if let Some(base) = without_bracket.strip_suffix('Z') {
        return Ok((base, Some(0), zone_name));
    }
    if let Some(pos) = without_bracket.rfind(['+', '-']) {
        let offset = parse_offset(&without_bracket[pos..])?;
        return Ok((&without_bracket[..pos], Some(offset), zone_name));
    }
    Ok((without_bracket, None, zone_name))
}

fn parse_offset(text: &str) -> Result<i32> {
    if text == "Z" || text == "z" {
        return Ok(0);
    }
    let sign = if text.starts_with('-') {
        -1
    } else if text.starts_with('+') {
        1
    } else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("invalid timezone offset `{text}`"),
        ));
    };
    let body = &text[1..];
    let parts: Vec<&str> = body.split(':').collect();
    let (hours, mins, secs) = match parts.as_slice() {
        [hh] if hh.len() == 2 => (hh.parse::<i32>().ok(), Some(0), Some(0)),
        [hh] if hh.len() == 4 => (
            hh[..2].parse::<i32>().ok(),
            hh[2..].parse::<i32>().ok(),
            Some(0),
        ),
        [hh] => (hh.parse::<i32>().ok(), Some(0), Some(0)),
        [hh, mm] => (hh.parse::<i32>().ok(), mm.parse::<i32>().ok(), Some(0)),
        [hh, mm, ss] => (
            hh.parse::<i32>().ok(),
            mm.parse::<i32>().ok(),
            ss.parse::<i32>().ok(),
        ),
        _ => (None, None, None),
    };
    match (hours, mins, secs) {
        (Some(h), Some(m), Some(s)) if h <= 18 && m < 60 && s < 60 => {
            Ok(sign * (h * 3600 + m * 60 + s))
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("invalid timezone offset `{text}`"),
        )),
    }
}

fn resolve_offset_or_zero(tz: Option<&str>, local: NaiveDateTime) -> Result<i32> {
    match tz {
        None => Ok(0),
        Some(spec) => Ok(resolve_zone(Some(spec), local)?.0),
    }
}

pub(super) fn resolve_zone(
    tz: Option<&str>,
    local: NaiveDateTime,
) -> Result<(i32, Option<String>)> {
    let Some(spec) = tz else {
        return Ok((0, None));
    };
    if let Ok(offset) = parse_offset(spec) {
        return Ok((offset, None));
    }
    let found = turso_pg_tz::lookup(spec).ok_or_else(|| {
        cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unknown IANA timezone `{spec}`"),
        )
    })?;
    let local_secs = local.and_utc().timestamp();
    let resolved = found.zone().resolve_local(local_secs);
    Ok((resolved.offset.utc_offset, Some(found.name().to_owned())))
}

pub(super) fn resolve_zone_at_utc(spec: &str, utc_secs: i64) -> Result<(i32, Option<String>)> {
    if let Ok(offset) = parse_offset(spec) {
        return Ok((offset, None));
    }
    let found = turso_pg_tz::lookup(spec).ok_or_else(|| {
        cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unknown IANA timezone `{spec}`"),
        )
    })?;
    let zone: &Zone = found.zone();
    let offset = zone.offset_at(utc_secs);
    Ok((offset.utc_offset, Some(found.name().to_owned())))
}

pub(super) fn temporal_epoch_secs_nanos(temporal: &Temporal) -> Result<(i64, i64)> {
    match temporal {
        Temporal::ZonedDateTime {
            local, offset_secs, ..
        } => {
            let utc_secs = local.and_utc().timestamp() - i64::from(*offset_secs);
            Ok((
                utc_secs,
                i64::from(local.and_utc().timestamp_subsec_nanos()),
            ))
        }
        Temporal::LocalDateTime(dt) => Ok((
            dt.and_utc().timestamp(),
            i64::from(dt.and_utc().timestamp_subsec_nanos()),
        )),
        Temporal::Date(d) => {
            let dt = NaiveDateTime::new(*d, NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"));
            Ok((dt.and_utc().timestamp(), 0))
        }
        Temporal::LocalTime(t) => Ok((
            i64::from(t.num_seconds_from_midnight()),
            i64::from(t.nanosecond()),
        )),
        Temporal::OffsetTime { time, offset_secs } => Ok((
            i64::from(time.num_seconds_from_midnight()) - i64::from(*offset_secs),
            i64::from(time.nanosecond()),
        )),
    }
}

pub(super) fn render_temporal(temporal: &Temporal) -> String {
    match temporal {
        Temporal::Date(d) => d.format("%Y-%m-%d").to_string(),
        Temporal::LocalTime(t) => render_time(*t),
        Temporal::OffsetTime { time, offset_secs } => {
            format!("{}{}", render_time(*time), render_offset(*offset_secs))
        }
        Temporal::LocalDateTime(dt) => {
            format!(
                "{}T{}",
                dt.date().format("%Y-%m-%d"),
                render_time(dt.time())
            )
        }
        Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        } => {
            let base = format!(
                "{}T{}{}",
                local.date().format("%Y-%m-%d"),
                render_time(local.time()),
                render_offset(*offset_secs)
            );
            match zone_name {
                Some(name) if name != "UTC" => format!("{base}[{name}]"),
                _ => base,
            }
        }
    }
}

fn render_time(time: NaiveTime) -> String {
    let nanos = time.nanosecond();
    if time.second() == 0 && nanos == 0 {
        return time.format("%H:%M").to_string();
    }
    let base = time.format("%H:%M:%S").to_string();
    if nanos == 0 {
        base
    } else {
        let frac = format!("{nanos:09}");
        format!("{base}.{}", frac.trim_end_matches('0'))
    }
}

pub(super) fn render_offset(offset_secs: i32) -> String {
    if offset_secs == 0 {
        return "Z".to_owned();
    }
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let hours = abs / 3600;
    let mins = (abs % 3600) / 60;
    let secs = abs % 60;
    if secs == 0 {
        format!("{sign}{hours:02}:{mins:02}")
    } else {
        format!("{sign}{hours:02}:{mins:02}:{secs:02}")
    }
}

pub(super) fn arg_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Numeric(Numeric::Integer(v))) => Some(*v),
        Some(Value::Numeric(Numeric::Float(v))) => Some(f64::from(*v) as i64),
        _ => None,
    }
}

fn opt_map_i64(map: &serde_json::Map<String, JsonValue>, key: &str) -> Option<i64> {
    map.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn weekday_from_monday_one(day: u32) -> Option<chrono::Weekday> {
    match day {
        1 => Some(chrono::Weekday::Mon),
        2 => Some(chrono::Weekday::Tue),
        3 => Some(chrono::Weekday::Wed),
        4 => Some(chrono::Weekday::Thu),
        5 => Some(chrono::Weekday::Fri),
        6 => Some(chrono::Weekday::Sat),
        7 => Some(chrono::Weekday::Sun),
        _ => None,
    }
}

pub(super) fn build_temporal_from_map(
    kind: &str,
    map: &serde_json::Map<String, JsonValue>,
) -> Result<Temporal> {
    build_temporal_from_map_with_tz_mode(kind, map, true)
}

pub(super) fn build_temporal_from_map_with_tz_mode(
    kind: &str,
    map: &serde_json::Map<String, JsonValue>,
    convert_tz: bool,
) -> Result<Temporal> {
    let kind_lc = kind.to_ascii_lowercase();
    let base_dt = map
        .get("datetime")
        .and_then(JsonValue::as_str)
        .map(parse_temporal)
        .transpose()?;
    let base_d = map
        .get("date")
        .and_then(JsonValue::as_str)
        .map(parse_temporal)
        .transpose()?;
    let base_t = map
        .get("time")
        .and_then(JsonValue::as_str)
        .map(parse_temporal)
        .transpose()?;

    let tz_str = map.get("timezone").and_then(JsonValue::as_str);

    // Epoch construction for datetime({epochSeconds, nanosecond}) / datetime({epochMillis})
    if kind_lc == "datetime" {
        if let Some(secs) = opt_map_i64(map, "epochSeconds") {
            let nanos = opt_map_i64(map, "nanosecond").unwrap_or(0) as u32;
            let utc = chrono::DateTime::from_timestamp(secs, nanos).ok_or_else(|| {
                cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid epochSeconds timestamp")
            })?;
            let (offset_secs, zone_name) = match tz_str {
                Some(spec) => resolve_zone_at_utc(spec, secs)?,
                None => (0, None),
            };
            let fixed = FixedOffset::east_opt(offset_secs)
                .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
            return Ok(Temporal::ZonedDateTime {
                local: utc.with_timezone(&fixed).naive_local(),
                offset_secs,
                zone_name,
            });
        }
        if let Some(millis) = opt_map_i64(map, "epochMillis") {
            let secs = millis.div_euclid(1_000);
            let nanos = (millis.rem_euclid(1_000) * 1_000_000) as u32;
            let utc = chrono::DateTime::from_timestamp(secs, nanos).ok_or_else(|| {
                cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid epochMillis timestamp")
            })?;
            let (offset_secs, zone_name) = match tz_str {
                Some(spec) => resolve_zone_at_utc(spec, secs)?,
                None => (0, None),
            };
            let fixed = FixedOffset::east_opt(offset_secs)
                .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
            return Ok(Temporal::ZonedDateTime {
                local: utc.with_timezone(&fixed).naive_local(),
                offset_secs,
                zone_name,
            });
        }
    }

    let extract_date = |t: &Temporal| -> Option<NaiveDate> {
        match t {
            Temporal::Date(d) => Some(*d),
            Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => {
                Some(dt.date())
            }
            _ => None,
        }
    };
    let extract_time = |t: &Temporal| -> Option<NaiveTime> {
        match t {
            Temporal::LocalTime(tm) | Temporal::OffsetTime { time: tm, .. } => Some(*tm),
            Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => {
                Some(dt.time())
            }
            _ => None,
        }
    };
    let extract_zone = |t: &Temporal| -> Option<(i32, Option<String>)> {
        match t {
            Temporal::OffsetTime { offset_secs, .. } => Some((*offset_secs, None)),
            Temporal::ZonedDateTime {
                offset_secs,
                zone_name,
                ..
            } => Some((*offset_secs, zone_name.clone())),
            _ => None,
        }
    };

    let mut inherited_date = base_d
        .as_ref()
        .and_then(extract_date)
        .or_else(|| base_dt.as_ref().and_then(extract_date));
    let mut inherited_time = base_t
        .as_ref()
        .and_then(extract_time)
        .or_else(|| base_dt.as_ref().and_then(extract_time));
    let inherited_zone = base_t
        .as_ref()
        .and_then(extract_zone)
        .or_else(|| base_dt.as_ref().and_then(extract_zone));

    // When `convert_tz` is true and a zoned base value (`time` or `datetime`)
    // is re-targeted to a new `timezone`, Cypher converts the instant into the
    // target timezone BEFORE applying any explicit component overrides in `map`.
    let converted_zone = if convert_tz {
        if let (Some(spec), Some((old_off, _))) = (tz_str, &inherited_zone) {
            if kind_lc == "datetime" {
                let eff_date = match inherited_date {
                    Some(d) => Some(d),
                    None => build_date_from_map(map, None)?,
                };
                if let (Some(d), Some(t)) = (eff_date, inherited_time) {
                    let utc_secs =
                        NaiveDateTime::new(d, t).and_utc().timestamp() - i64::from(*old_off);
                    let (new_off, new_name) = resolve_zone_at_utc(spec, utc_secs)?;
                    let shifted = NaiveDateTime::new(d, t)
                        + chrono::Duration::seconds(i64::from(new_off) - i64::from(*old_off));
                    if inherited_date.is_some() {
                        inherited_date = Some(shifted.date());
                    }
                    inherited_time = Some(shifted.time());
                    Some((new_off, new_name))
                } else {
                    None
                }
            } else if kind_lc == "time" {
                if let Some(t) = inherited_time {
                    let ref_date = inherited_date
                        .unwrap_or_else(|| NaiveDate::from_ymd_opt(2000, 1, 1).unwrap());
                    let new_off =
                        resolve_offset_or_zero(Some(spec), NaiveDateTime::new(ref_date, t))?;
                    let (shifted, _) = t.overflowing_add_signed(chrono::Duration::seconds(
                        i64::from(new_off) - i64::from(*old_off),
                    ));
                    inherited_time = Some(shifted);
                    Some((new_off, None))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let date_opt = build_date_from_map(map, inherited_date)?;
    let time = build_time_from_map(map, inherited_time)?;
    let default_date = date_opt.unwrap_or_else(|| NaiveDate::from_ymd_opt(2000, 1, 1).unwrap());

    match kind_lc.as_str() {
        "date" => {
            let d = date_opt.ok_or_else(|| {
                cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "date() map requires year or base date",
                )
            })?;
            Ok(Temporal::Date(d))
        }
        "localtime" => Ok(Temporal::LocalTime(time)),
        "time" => {
            let offset_secs = match (converted_zone, tz_str) {
                (Some((off, _)), _) => off,
                (None, Some(spec)) => {
                    resolve_offset_or_zero(Some(spec), NaiveDateTime::new(default_date, time))?
                }
                (None, None) => inherited_zone.map_or(0, |(off, _)| off),
            };
            Ok(Temporal::OffsetTime { time, offset_secs })
        }
        "localdatetime" => {
            let d = date_opt.ok_or_else(|| {
                cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "localdatetime() map requires year or base date",
                )
            })?;
            Ok(Temporal::LocalDateTime(NaiveDateTime::new(d, time)))
        }
        "datetime" => {
            let d = date_opt.ok_or_else(|| {
                cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "datetime() map requires year or base date",
                )
            })?;
            let local = NaiveDateTime::new(d, time);
            let (offset_secs, zone_name) = match (converted_zone, tz_str) {
                (Some(z), _) => z,
                (None, Some(spec)) => resolve_zone(Some(spec), local)?,
                (None, None) => inherited_zone.unwrap_or((0, None)),
            };
            Ok(Temporal::ZonedDateTime {
                local,
                offset_secs,
                zone_name,
            })
        }
        other => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unknown temporal kind `{other}`"),
        )),
    }
}

fn build_date_from_map(
    map: &serde_json::Map<String, JsonValue>,
    inherited: Option<NaiveDate>,
) -> Result<Option<NaiveDate>> {
    let year_opt = opt_map_i64(map, "year");
    if year_opt.is_none() && inherited.is_none() {
        return Ok(None);
    }

    if let Some(week) = opt_map_i64(map, "week").or_else(|| {
        opt_map_i64(map, "dayOfWeek")
            .and_then(|_| inherited.map(|d| i64::from(d.iso_week().week())))
    }) {
        let week_year =
            year_opt.unwrap_or_else(|| i64::from(inherited.unwrap().iso_week().year())) as i32;
        let default_dow = inherited.map_or(1u32, |d| d.weekday().number_from_monday());
        let dow_num = opt_map_i64(map, "dayOfWeek").map_or(default_dow, |v| v as u32);
        let wd = weekday_from_monday_one(dow_num).ok_or_else(|| {
            cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("invalid dayOfWeek {dow_num}"),
            )
        })?;
        let d = NaiveDate::from_isoywd_opt(week_year, week as u32, wd).ok_or_else(|| {
            cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("invalid week date {week_year}-W{week}-{dow_num}"),
            )
        })?;
        return Ok(Some(d));
    }

    let year = year_opt.unwrap_or_else(|| i64::from(inherited.unwrap().year())) as i32;

    if let Some(ordinal) = opt_map_i64(map, "ordinalDay") {
        let d = NaiveDate::from_yo_opt(year, ordinal as u32).ok_or_else(|| {
            cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("invalid ordinal date {year}-{ordinal}"),
            )
        })?;
        return Ok(Some(d));
    }

    if let Some(quarter) = opt_map_i64(map, "quarter") {
        if !(1..=4).contains(&quarter) {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("invalid quarter {quarter}"),
            ));
        }
        let start_month = ((quarter - 1) * 3 + 1) as u32;
        let q_start = NaiveDate::from_ymd_opt(year, start_month, 1).ok_or_else(|| {
            cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid quarter start date")
        })?;
        let default_doq = inherited.map_or(1i64, |d| {
            let qs_m = (d.month() - 1) / 3 * 3 + 1;
            let qs = NaiveDate::from_ymd_opt(d.year(), qs_m, 1).expect("valid");
            i64::from(d.ordinal() - qs.ordinal() + 1)
        });
        let doq = opt_map_i64(map, "dayOfQuarter").unwrap_or(default_doq);
        let d = q_start
            .checked_add_signed(chrono::Duration::days(doq - 1))
            .ok_or_else(|| {
                cypher_limbo_error(STATUS_DATA_EXCEPTION, "dayOfQuarter out of range")
            })?;
        return Ok(Some(d));
    }

    let month = opt_map_i64(map, "month")
        .map(|v| v as u32)
        .or_else(|| inherited.map(|d| d.month()))
        .unwrap_or(1);
    let day = opt_map_i64(map, "day")
        .map(|v| v as u32)
        .or_else(|| inherited.map(|d| d.day()))
        .unwrap_or(1);
    let d = NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| {
        cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid calendar date components")
    })?;
    Ok(Some(d))
}

fn build_time_from_map(
    map: &serde_json::Map<String, JsonValue>,
    inherited: Option<NaiveTime>,
) -> Result<NaiveTime> {
    let hour = opt_map_i64(map, "hour")
        .map(|v| v as u32)
        .or_else(|| inherited.map(|t| t.hour()))
        .unwrap_or(0);
    let minute = opt_map_i64(map, "minute")
        .map(|v| v as u32)
        .or_else(|| inherited.map(|t| t.minute()))
        .unwrap_or(0);
    let second = opt_map_i64(map, "second")
        .map(|v| v as u32)
        .or_else(|| inherited.map(|t| t.second()))
        .unwrap_or(0);
    let has_subsec = ["millisecond", "microsecond", "nanosecond"]
        .iter()
        .any(|k| map.contains_key(*k));
    let nano = if has_subsec {
        let base_ns = inherited.map_or(0u64, |t| u64::from(t.nanosecond()));
        let ms = opt_map_i64(map, "millisecond").map_or_else(
            || {
                if map.contains_key("microsecond") || map.contains_key("nanosecond") {
                    base_ns / 1_000_000
                } else {
                    0
                }
            },
            |v| v as u64,
        );
        let us = opt_map_i64(map, "microsecond").map_or_else(
            || {
                if map.contains_key("nanosecond") {
                    (base_ns % 1_000_000) / 1_000
                } else {
                    0
                }
            },
            |v| v as u64,
        );
        let ns = opt_map_i64(map, "nanosecond").map_or(0, |v| v as u64);
        (ms * 1_000_000 + us * 1_000 + ns) as u32
    } else {
        inherited.map_or(0, |t| t.nanosecond())
    };
    NaiveTime::from_hms_nano_opt(hour, minute, second, nano)
        .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid time components"))
}

pub(super) fn coerce_temporal_kind(kind: &str, temporal: Temporal) -> Result<Temporal> {
    let zero_time = NaiveTime::from_hms_opt(0, 0, 0).expect("midnight");
    match (kind.to_ascii_lowercase().as_str(), temporal) {
        ("date", Temporal::Date(d)) => Ok(Temporal::Date(d)),
        ("date", Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::Date(dt.date()))
        }
        ("localtime", Temporal::LocalTime(t))
        | ("localtime", Temporal::OffsetTime { time: t, .. }) => Ok(Temporal::LocalTime(t)),
        ("localtime", Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::LocalTime(dt.time()))
        }
        ("time", Temporal::OffsetTime { time, offset_secs }) => {
            Ok(Temporal::OffsetTime { time, offset_secs })
        }
        ("time", Temporal::LocalTime(time)) => Ok(Temporal::OffsetTime {
            time,
            offset_secs: 0,
        }),
        (
            "time",
            Temporal::ZonedDateTime {
                local, offset_secs, ..
            },
        ) => Ok(Temporal::OffsetTime {
            time: local.time(),
            offset_secs,
        }),
        ("time", Temporal::LocalDateTime(local)) => Ok(Temporal::OffsetTime {
            time: local.time(),
            offset_secs: 0,
        }),
        ("localdatetime", Temporal::LocalDateTime(dt))
        | ("localdatetime", Temporal::ZonedDateTime { local: dt, .. }) => {
            Ok(Temporal::LocalDateTime(dt))
        }
        ("localdatetime", Temporal::Date(d)) => {
            Ok(Temporal::LocalDateTime(NaiveDateTime::new(d, zero_time)))
        }
        (
            "datetime",
            Temporal::ZonedDateTime {
                local,
                offset_secs,
                zone_name,
            },
        ) => Ok(Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        }),
        ("datetime", Temporal::LocalDateTime(local)) => Ok(Temporal::ZonedDateTime {
            local,
            offset_secs: 0,
            zone_name: None,
        }),
        ("datetime", Temporal::Date(d)) => Ok(Temporal::ZonedDateTime {
            local: NaiveDateTime::new(d, zero_time),
            offset_secs: 0,
            zone_name: None,
        }),
        (_, other) => Ok(other),
    }
}

pub(super) fn map_f64(map: &serde_json::Map<String, JsonValue>, key: &str) -> f64 {
    map.get(key).and_then(JsonValue::as_f64).unwrap_or(0.0)
}

pub(super) fn extract_time_secs_nanos(t: &Temporal) -> (i64, i64) {
    match t {
        Temporal::Date(_) => (0, 0),
        Temporal::LocalTime(tm) => (
            i64::from(tm.num_seconds_from_midnight()),
            i64::from(tm.nanosecond()),
        ),
        Temporal::OffsetTime { time, offset_secs } => (
            i64::from(time.num_seconds_from_midnight()) - i64::from(*offset_secs),
            i64::from(time.nanosecond()),
        ),
        Temporal::LocalDateTime(dt) => (
            i64::from(dt.time().num_seconds_from_midnight()),
            i64::from(dt.time().nanosecond()),
        ),
        Temporal::ZonedDateTime {
            local, offset_secs, ..
        } => (
            i64::from(local.time().num_seconds_from_midnight()) - i64::from(*offset_secs),
            i64::from(local.time().nanosecond()),
        ),
    }
}

pub(super) fn extract_temporal_date(t: &Temporal) -> Option<NaiveDate> {
    match t {
        Temporal::Date(d) => Some(*d),
        Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => Some(dt.date()),
        _ => None,
    }
}

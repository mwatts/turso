//! Pure-Rust Cypher/GQL temporal and duration functions backed by `chrono`
//! and `turso_pg_tz` (sharing the PostgreSQL frontend's bundled IANA database).

use chrono::{Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use serde_json::Value as JsonValue;
use turso_core::{Numeric, Result, Value};
use turso_pg_tz::Zone;

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION};

const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// Four-component Cypher duration: months, days, seconds, and nanoseconds do
/// not implicitly roll across unit boundaries (`P1DT25H` preserves 1 day + 25h).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Dur {
    months: i64,
    days: i64,
    seconds: i64,
    nanos: i64,
}

impl Dur {
    fn normalize(months: i64, days: i64, seconds: i64, nanos: i64) -> Self {
        let extra_secs = nanos / NANOS_PER_SECOND;
        let rem_nanos = nanos % NANOS_PER_SECOND;
        Self {
            months,
            days,
            seconds: seconds.saturating_add(extra_secs),
            nanos: rem_nanos,
        }
    }

    fn render(self) -> String {
        if self.months == 0 && self.days == 0 && self.seconds == 0 && self.nanos == 0 {
            return "PT0S".to_owned();
        }
        let mut out = String::from("P");
        if self.months != 0 {
            let years = self.months / 12;
            let months = self.months % 12;
            if years != 0 {
                out.push_str(&format!("{years}Y"));
            }
            if months != 0 {
                out.push_str(&format!("{months}M"));
            }
        }
        if self.days != 0 {
            out.push_str(&format!("{}D", self.days));
        }
        if self.seconds != 0 || self.nanos != 0 {
            out.push('T');
            let total_nanos =
                i128::from(self.seconds) * i128::from(NANOS_PER_SECOND) + i128::from(self.nanos);
            let negative = total_nanos < 0;
            let abs = total_nanos.unsigned_abs();
            let total_secs = abs / u128::from(NANOS_PER_SECOND as u64);
            let sub_nanos = (abs % u128::from(NANOS_PER_SECOND as u64)) as u32;
            let hours = total_secs / 3600;
            let mins = (total_secs % 3600) / 60;
            let secs = total_secs % 60;
            let sign = if negative { "-" } else { "" };
            if hours != 0 {
                out.push_str(&format!("{sign}{hours}H"));
            }
            if mins != 0 {
                out.push_str(&format!("{sign}{mins}M"));
            }
            if secs != 0 || sub_nanos != 0 || (hours == 0 && mins == 0) {
                if sub_nanos == 0 {
                    out.push_str(&format!("{sign}{secs}S"));
                } else {
                    let frac = format!("{sub_nanos:09}");
                    let trimmed = frac.trim_end_matches('0');
                    out.push_str(&format!("{sign}{secs}.{trimmed}S"));
                }
            }
        }
        out
    }

    fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let (sign, rest) = if let Some(body) = trimmed.strip_prefix("-P") {
            (-1i64, body)
        } else if let Some(body) = trimmed.strip_prefix("+P") {
            (1i64, body)
        } else {
            let body = trimmed.strip_prefix('P')?;
            (1i64, body)
        };
        if rest.is_empty() {
            return None;
        }
        let (date_part, time_part) = match rest.split_once('T') {
            Some((d, t)) => (d, Some(t)),
            None => (rest, None),
        };
        let mut months = 0i64;
        let mut days = 0i64;
        let mut seconds = 0i64;
        let mut nanos = 0i64;
        parse_iso_section(
            date_part,
            false,
            sign,
            &mut months,
            &mut days,
            &mut seconds,
            &mut nanos,
        )?;
        if let Some(time_part) = time_part {
            if time_part.is_empty() {
                return None;
            }
            parse_iso_section(
                time_part,
                true,
                sign,
                &mut months,
                &mut days,
                &mut seconds,
                &mut nanos,
            )?;
        }
        Some(Self::normalize(months, days, seconds, nanos))
    }
}

#[derive(Debug, Clone)]
enum Temporal {
    Date(NaiveDate),
    LocalTime(NaiveTime),
    OffsetTime {
        time: NaiveTime,
        offset_secs: i32,
    },
    LocalDateTime(NaiveDateTime),
    ZonedDateTime {
        local: NaiveDateTime,
        offset_secs: i32,
        zone_name: Option<String>,
    },
}

pub(super) fn duration_make(args: &[Value]) -> Result<Value> {
    if args.iter().any(|arg| matches!(arg, Value::Null)) {
        return Ok(Value::Null);
    }
    if args.len() == 1 {
        if let Value::Text(text) = &args[0] {
            if let Ok(JsonValue::Object(map)) = serde_json::from_str::<JsonValue>(text.as_str()) {
                let years = map_i64(&map, "years");
                let quarters = map_i64(&map, "quarters");
                let months = map_i64(&map, "months");
                let weeks = map_i64(&map, "weeks");
                let days = map_i64(&map, "days");
                let hours = map_i64(&map, "hours");
                let minutes = map_i64(&map, "minutes");
                let seconds = map_i64(&map, "seconds");
                let millis = map_i64(&map, "milliseconds");
                let micros = map_i64(&map, "microseconds");
                let nanos = map_i64(&map, "nanoseconds");
                let total_months = years * 12 + quarters * 3 + months;
                let total_days = weeks * 7 + days;
                let total_secs = hours * 3600 + minutes * 60 + seconds;
                let total_nanos = millis * 1_000_000 + micros * 1_000 + nanos;
                return Ok(Value::build_text(
                    Dur::normalize(total_months, total_days, total_secs, total_nanos).render(),
                ));
            }
            return duration_parse(args);
        }
    }
    let months = arg_i64(args.first()).unwrap_or(0);
    let days = arg_i64(args.get(1)).unwrap_or(0);
    let seconds = arg_i64(args.get(2)).unwrap_or(0);
    let nanos = arg_i64(args.get(3)).unwrap_or(0);
    Ok(Value::build_text(
        Dur::normalize(months, days, seconds, nanos).render(),
    ))
}

pub(super) fn duration_parse(args: &[Value]) -> Result<Value> {
    let Some(Value::Text(text)) = args.first() else {
        return Ok(Value::Null);
    };
    let dur = Dur::parse(text.as_str()).ok_or_else(|| {
        cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("invalid ISO-8601 duration `{}`", text.as_str()),
        )
    })?;
    Ok(Value::build_text(dur.render()))
}

pub(super) fn duration_get(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(raw)), Some(Value::Text(field))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let dur = Dur::parse(raw.as_str()).ok_or_else(|| {
        cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("invalid duration `{}`", raw.as_str()),
        )
    })?;
    let total_nanos =
        i128::from(dur.seconds) * i128::from(NANOS_PER_SECOND) + i128::from(dur.nanos);
    let val = match field.as_str().to_ascii_lowercase().as_str() {
        "years" => dur.months / 12,
        "quarters" => dur.months / 3,
        "months" => dur.months,
        "monthsofyear" => dur.months % 12,
        "weeks" => dur.days / 7,
        "days" => dur.days,
        "daysofweek" => dur.days % 7,
        "hours" => dur.seconds / 3600,
        "minutes" => dur.seconds / 60,
        "minutesofhour" => (dur.seconds / 60) % 60,
        "seconds" => dur.seconds,
        "secondsofminute" => dur.seconds % 60,
        "milliseconds" => (total_nanos / 1_000_000) as i64,
        "millisecondsofsecond" => dur.nanos / 1_000_000,
        "microseconds" => (total_nanos / 1_000) as i64,
        "microsecondsofsecond" => dur.nanos / 1_000,
        "nanoseconds" => total_nanos as i64,
        "nanosecondsofsecond" => dur.nanos,
        other => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("unknown duration field `{other}`"),
            ));
        }
    };
    Ok(Value::from_i64(val))
}

pub(super) fn duration_add(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(a)), Some(Value::Text(b))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let da = parse_dur(a.as_str())?;
    let db = parse_dur(b.as_str())?;
    Ok(Value::build_text(
        Dur::normalize(
            da.months + db.months,
            da.days + db.days,
            da.seconds + db.seconds,
            da.nanos + db.nanos,
        )
        .render(),
    ))
}

pub(super) fn duration_neg(args: &[Value]) -> Result<Value> {
    let Some(Value::Text(raw)) = args.first() else {
        return Ok(Value::Null);
    };
    let d = parse_dur(raw.as_str())?;
    Ok(Value::build_text(
        Dur::normalize(-d.months, -d.days, -d.seconds, -d.nanos).render(),
    ))
}

pub(super) fn duration_between(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(start_raw)), Some(Value::Text(end_raw))) = (args.first(), args.get(1))
    else {
        return Ok(Value::Null);
    };
    let mode = match args.get(2) {
        Some(Value::Text(mode)) => mode.as_str(),
        _ => "between",
    };
    let start = parse_temporal(start_raw.as_str())?;
    let end = parse_temporal(end_raw.as_str())?;
    let dur = match (start, end) {
        (Temporal::Date(a), Temporal::Date(b)) => {
            let days = (b - a).num_days();
            match mode {
                "inMonths" => {
                    let months = i64::from(b.year() - a.year()) * 12
                        + i64::from(b.month() as i32 - a.month() as i32);
                    Dur::normalize(months, 0, 0, 0)
                }
                "inDays" => Dur::normalize(0, days, 0, 0),
                _ => Dur::normalize(0, days, 0, 0),
            }
        }
        (a, b) => {
            let (sa, na) = temporal_epoch_secs_nanos(&a)?;
            let (sb, nb) = temporal_epoch_secs_nanos(&b)?;
            let diff_secs = sb - sa;
            let diff_nanos = nb - na;
            match mode {
                "inDays" => Dur::normalize(0, diff_secs / 86_400, 0, 0),
                _ => Dur::normalize(0, 0, diff_secs, diff_nanos),
            }
        }
    };
    Ok(Value::build_text(dur.render()))
}

pub(super) fn temporal_parse(args: &[Value]) -> Result<Value> {
    let (kind, raw) = match (args.first(), args.get(1)) {
        (Some(Value::Text(kind)), Some(Value::Text(raw))) => (Some(kind.as_str()), raw.as_str()),
        (Some(Value::Text(raw)), None) => (None, raw.as_str()),
        _ => return Ok(Value::Null),
    };
    let parsed = match kind {
        Some(kind) => parse_temporal_kind(kind, raw)?,
        None => parse_temporal(raw)?,
    };
    Ok(Value::build_text(render_temporal(&parsed)))
}

pub(super) fn temporal_make(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(kind)), Some(Value::Text(spec_raw))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let map: serde_json::Map<String, JsonValue> = serde_json::from_str(spec_raw.as_str())
        .map_err(|_| cypher_limbo_error(STATUS_DATA_EXCEPTION, "temporal_make expects JSON map"))?;
    let year = map.get("year").and_then(JsonValue::as_i64).unwrap_or(1) as i32;
    let month = map.get("month").and_then(JsonValue::as_u64).unwrap_or(1) as u32;
    let day = map.get("day").and_then(JsonValue::as_u64).unwrap_or(1) as u32;
    let hour = map.get("hour").and_then(JsonValue::as_u64).unwrap_or(0) as u32;
    let minute = map.get("minute").and_then(JsonValue::as_u64).unwrap_or(0) as u32;
    let second = map.get("second").and_then(JsonValue::as_u64).unwrap_or(0) as u32;
    let nano = map
        .get("millisecond")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0)
        * 1_000_000
        + map
            .get("microsecond")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            * 1_000
        + map
            .get("nanosecond")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
    let date = NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| {
        cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid calendar date components")
    })?;
    let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nano as u32)
        .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid time components"))?;
    let tz_str = map.get("timezone").and_then(JsonValue::as_str);
    let value = match kind.as_str().to_ascii_lowercase().as_str() {
        "date" => Temporal::Date(date),
        "localtime" => Temporal::LocalTime(time),
        "time" => {
            let offset_secs = resolve_offset_or_zero(tz_str, NaiveDateTime::new(date, time))?;
            Temporal::OffsetTime { time, offset_secs }
        }
        "localdatetime" => Temporal::LocalDateTime(NaiveDateTime::new(date, time)),
        "datetime" => {
            let local = NaiveDateTime::new(date, time);
            let (offset_secs, zone_name) = resolve_zone(tz_str, local)?;
            Temporal::ZonedDateTime {
                local,
                offset_secs,
                zone_name,
            }
        }
        other => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("unknown temporal kind `{other}`"),
            ));
        }
    };
    Ok(Value::build_text(render_temporal(&value)))
}

pub(super) fn temporal_truncate(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(unit)), Some(Value::Text(raw))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let temporal = parse_temporal(raw.as_str())?;
    let truncated = truncate_temporal(temporal, unit.as_str())?;
    Ok(Value::build_text(render_temporal(&truncated)))
}

pub(super) fn temporal_get(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(raw)), Some(Value::Text(field))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let temporal = parse_temporal(raw.as_str())?;
    let field_lc = field.as_str().to_ascii_lowercase();
    let date = match &temporal {
        Temporal::Date(d) => Some(*d),
        Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => Some(dt.date()),
        Temporal::LocalTime(_) | Temporal::OffsetTime { .. } => None,
    };
    let time = match &temporal {
        Temporal::LocalTime(t) | Temporal::OffsetTime { time: t, .. } => Some(*t),
        Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => Some(dt.time()),
        Temporal::Date(_) => None,
    };
    match field_lc.as_str() {
        "year" => Ok(date.map_or(Value::Null, |d| Value::from_i64(i64::from(d.year())))),
        "quarter" => Ok(date.map_or(Value::Null, |d| {
            Value::from_i64(i64::from((d.month() - 1) / 3 + 1))
        })),
        "month" => Ok(date.map_or(Value::Null, |d| Value::from_i64(i64::from(d.month())))),
        "week" => Ok(date.map_or(Value::Null, |d| {
            Value::from_i64(i64::from(d.iso_week().week()))
        })),
        "day" => Ok(date.map_or(Value::Null, |d| Value::from_i64(i64::from(d.day())))),
        "ordinalday" => Ok(date.map_or(Value::Null, |d| Value::from_i64(i64::from(d.ordinal())))),
        "dayofweek" => Ok(date.map_or(Value::Null, |d| {
            Value::from_i64(i64::from(d.weekday().number_from_monday()))
        })),
        "hour" => Ok(time.map_or(Value::Null, |t| Value::from_i64(i64::from(t.hour())))),
        "minute" => Ok(time.map_or(Value::Null, |t| Value::from_i64(i64::from(t.minute())))),
        "second" => Ok(time.map_or(Value::Null, |t| Value::from_i64(i64::from(t.second())))),
        "millisecond" => Ok(time.map_or(Value::Null, |t| {
            Value::from_i64(i64::from(t.nanosecond() / 1_000_000))
        })),
        "microsecond" => Ok(time.map_or(Value::Null, |t| {
            Value::from_i64(i64::from(t.nanosecond() / 1_000))
        })),
        "nanosecond" => {
            Ok(time.map_or(Value::Null, |t| Value::from_i64(i64::from(t.nanosecond()))))
        }
        "offsetseconds" => match temporal {
            Temporal::OffsetTime { offset_secs, .. }
            | Temporal::ZonedDateTime { offset_secs, .. } => {
                Ok(Value::from_i64(i64::from(offset_secs)))
            }
            _ => Ok(Value::Null),
        },
        "offset" => match temporal {
            Temporal::OffsetTime { offset_secs, .. }
            | Temporal::ZonedDateTime { offset_secs, .. } => {
                Ok(Value::build_text(render_offset(offset_secs)))
            }
            _ => Ok(Value::Null),
        },
        "timezone" => match temporal {
            Temporal::ZonedDateTime {
                zone_name: Some(name),
                ..
            } => Ok(Value::build_text(name)),
            Temporal::ZonedDateTime { offset_secs, .. }
            | Temporal::OffsetTime { offset_secs, .. } => {
                Ok(Value::build_text(render_offset(offset_secs)))
            }
            _ => Ok(Value::Null),
        },
        "epochseconds" => match temporal {
            Temporal::ZonedDateTime { .. } => {
                let (secs, _) = temporal_epoch_secs_nanos(&temporal)?;
                Ok(Value::from_i64(secs))
            }
            _ => Ok(Value::Null),
        },
        "epochmillis" => match temporal {
            Temporal::ZonedDateTime { .. } => {
                let (secs, nanos) = temporal_epoch_secs_nanos(&temporal)?;
                Ok(Value::from_i64(secs * 1_000 + nanos / 1_000_000))
            }
            _ => Ok(Value::Null),
        },
        other => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unknown temporal field `{other}`"),
        )),
    }
}

pub(super) fn temporal_now(args: &[Value]) -> Result<Value> {
    let kind = match args.first() {
        Some(Value::Text(k)) => k.as_str(),
        _ => "datetime",
    };
    let tz_name = match args.get(1) {
        Some(Value::Text(z)) => Some(z.as_str()),
        _ => None,
    };
    let now_utc = Utc::now();
    let utc_secs = now_utc.timestamp();
    let sub_nanos = now_utc.timestamp_subsec_nanos();
    let (offset_secs, zone_name) = match tz_name {
        Some(name) => {
            let (off, canon) = resolve_zone_at_utc(name, utc_secs)?;
            (off, canon)
        }
        None => (0, None),
    };
    let fixed =
        FixedOffset::east_opt(offset_secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let local = now_utc.with_timezone(&fixed).naive_local();
    let _ = sub_nanos;
    let temporal = match kind.to_ascii_lowercase().as_str() {
        "date" => Temporal::Date(local.date()),
        "localtime" => Temporal::LocalTime(local.time()),
        "time" => Temporal::OffsetTime {
            time: local.time(),
            offset_secs,
        },
        "localdatetime" => Temporal::LocalDateTime(local),
        "datetime" => Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        },
        other => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("unknown temporal_now kind `{other}`"),
            ));
        }
    };
    Ok(Value::build_text(render_temporal(&temporal)))
}

pub(super) fn datetime_add_duration(args: &[Value]) -> Result<Value> {
    shift_temporal_args(args, 1)
}

pub(super) fn datetime_sub_duration(args: &[Value]) -> Result<Value> {
    shift_temporal_args(args, -1)
}

fn shift_temporal_args(args: &[Value], sign: i64) -> Result<Value> {
    let (Some(Value::Text(t_raw)), Some(Value::Text(d_raw))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    let temporal = parse_temporal(t_raw.as_str())?;
    let dur = parse_dur(d_raw.as_str())?;
    let shifted = shift_temporal(temporal, dur, sign)?;
    Ok(Value::build_text(render_temporal(&shifted)))
}

fn shift_temporal(temporal: Temporal, dur: Dur, sign: i64) -> Result<Temporal> {
    let months = dur.months.saturating_mul(sign);
    let days = dur.days.saturating_mul(sign);
    let secs = dur.seconds.saturating_mul(sign);
    let nanos = dur.nanos.saturating_mul(sign);
    let time_delta = chrono::Duration::seconds(secs) + chrono::Duration::nanoseconds(nanos);
    match temporal {
        Temporal::Date(date) => {
            let shifted = add_months_days(date, months, days)?;
            Ok(Temporal::Date(shifted))
        }
        Temporal::LocalTime(time) => {
            let (shifted, _) = time.overflowing_add_signed(time_delta);
            Ok(Temporal::LocalTime(shifted))
        }
        Temporal::OffsetTime { time, offset_secs } => {
            let (shifted, _) = time.overflowing_add_signed(time_delta);
            Ok(Temporal::OffsetTime {
                time: shifted,
                offset_secs,
            })
        }
        Temporal::LocalDateTime(dt) => {
            let date = add_months_days(dt.date(), months, days)?;
            let shifted = NaiveDateTime::new(date, dt.time()) + time_delta;
            Ok(Temporal::LocalDateTime(shifted))
        }
        Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        } => {
            let date = add_months_days(local.date(), months, days)?;
            let after_date = NaiveDateTime::new(date, local.time());
            let new_local = after_date + time_delta;
            let new_offset = match &zone_name {
                Some(name) => resolve_zone(Some(name.as_str()), new_local)?.0,
                None => offset_secs,
            };
            Ok(Temporal::ZonedDateTime {
                local: new_local,
                offset_secs: new_offset,
                zone_name,
            })
        }
    }
}

fn add_months_days(date: NaiveDate, months: i64, days: i64) -> Result<NaiveDate> {
    let total_months = i64::from(date.year()) * 12 + i64::from(date.month() - 1) + months;
    let new_year = i32::try_from(total_months.div_euclid(12))
        .map_err(|_| cypher_limbo_error(STATUS_DATA_EXCEPTION, "date year out of range"))?;
    let new_month = (total_months.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(new_year, new_month);
    let clamped_day = date.day().min(max_day);
    let base = NaiveDate::from_ymd_opt(new_year, new_month, clamped_day)
        .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid shifted date"))?;
    base.checked_add_signed(chrono::Duration::days(days))
        .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "date out of range"))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let next_month_first = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    next_month_first
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

fn truncate_temporal(temporal: Temporal, unit: &str) -> Result<Temporal> {
    let unit_lc = unit.to_ascii_lowercase();
    let zero_time = NaiveTime::from_hms_opt(0, 0, 0).expect("valid midnight");
    let trunc_date = |d: NaiveDate| -> Result<NaiveDate> {
        match unit_lc.as_str() {
            "millennium" => NaiveDate::from_ymd_opt((d.year() / 1000) * 1000, 1, 1),
            "century" => NaiveDate::from_ymd_opt((d.year() / 100) * 100, 1, 1),
            "decade" => NaiveDate::from_ymd_opt((d.year() / 10) * 10, 1, 1),
            "year" => NaiveDate::from_ymd_opt(d.year(), 1, 1),
            "quarter" => NaiveDate::from_ymd_opt(d.year(), ((d.month() - 1) / 3) * 3 + 1, 1),
            "month" => NaiveDate::from_ymd_opt(d.year(), d.month(), 1),
            "week" => d.checked_sub_signed(chrono::Duration::days(i64::from(
                d.weekday().num_days_from_monday(),
            ))),
            "day" | "hour" | "minute" | "second" | "millisecond" | "microsecond" => Some(d),
            _ => None,
        }
        .ok_or_else(|| {
            cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("unsupported truncate unit `{unit}`"),
            )
        })
    };
    let trunc_time = |t: NaiveTime| -> Result<NaiveTime> {
        match unit_lc.as_str() {
            "millennium" | "century" | "decade" | "year" | "quarter" | "month" | "week" | "day" => {
                Some(zero_time)
            }
            "hour" => NaiveTime::from_hms_opt(t.hour(), 0, 0),
            "minute" => NaiveTime::from_hms_opt(t.hour(), t.minute(), 0),
            "second" => NaiveTime::from_hms_opt(t.hour(), t.minute(), t.second()),
            "millisecond" => NaiveTime::from_hms_nano_opt(
                t.hour(),
                t.minute(),
                t.second(),
                (t.nanosecond() / 1_000_000) * 1_000_000,
            ),
            "microsecond" => NaiveTime::from_hms_nano_opt(
                t.hour(),
                t.minute(),
                t.second(),
                (t.nanosecond() / 1_000) * 1_000,
            ),
            _ => None,
        }
        .ok_or_else(|| {
            cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                format!("unsupported truncate unit `{unit}`"),
            )
        })
    };
    match temporal {
        Temporal::Date(d) => Ok(Temporal::Date(trunc_date(d)?)),
        Temporal::LocalTime(t) => Ok(Temporal::LocalTime(trunc_time(t)?)),
        Temporal::OffsetTime { time, offset_secs } => Ok(Temporal::OffsetTime {
            time: trunc_time(time)?,
            offset_secs,
        }),
        Temporal::LocalDateTime(dt) => Ok(Temporal::LocalDateTime(NaiveDateTime::new(
            trunc_date(dt.date())?,
            trunc_time(dt.time())?,
        ))),
        Temporal::ZonedDateTime {
            local,
            offset_secs,
            zone_name,
        } => {
            let new_local =
                NaiveDateTime::new(trunc_date(local.date())?, trunc_time(local.time())?);
            Ok(Temporal::ZonedDateTime {
                local: new_local,
                offset_secs,
                zone_name,
            })
        }
    }
}

fn parse_dur(raw: &str) -> Result<Dur> {
    Dur::parse(raw).ok_or_else(|| {
        cypher_limbo_error(STATUS_DATA_EXCEPTION, format!("invalid duration `{raw}`"))
    })
}

fn parse_temporal_kind(kind: &str, raw: &str) -> Result<Temporal> {
    let parsed = parse_temporal(raw)?;
    match (kind.to_ascii_lowercase().as_str(), parsed) {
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
        ("localdatetime", Temporal::LocalDateTime(dt)) => Ok(Temporal::LocalDateTime(dt)),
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

fn parse_temporal(raw: &str) -> Result<Temporal> {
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
    Err(cypher_limbo_error(
        STATUS_DATA_EXCEPTION,
        format!("invalid date `{text}`"),
    ))
}

fn parse_time(text: &str) -> Result<NaiveTime> {
    for fmt in ["%H:%M:%S%.f", "%H:%M:%S", "%H:%M"] {
        if let Ok(time) = NaiveTime::parse_from_str(text, fmt) {
            return Ok(time);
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

fn resolve_zone(tz: Option<&str>, local: NaiveDateTime) -> Result<(i32, Option<String>)> {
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

fn resolve_zone_at_utc(spec: &str, utc_secs: i64) -> Result<(i32, Option<String>)> {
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

fn temporal_epoch_secs_nanos(temporal: &Temporal) -> Result<(i64, i64)> {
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

fn render_temporal(temporal: &Temporal) -> String {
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
                Some(name) => format!("{base}[{name}]"),
                None => base,
            }
        }
    }
}

fn render_time(time: NaiveTime) -> String {
    let base = time.format("%H:%M:%S").to_string();
    let nanos = time.nanosecond();
    if nanos == 0 {
        base
    } else {
        let frac = format!("{nanos:09}");
        format!("{base}.{}", frac.trim_end_matches('0'))
    }
}

fn render_offset(offset_secs: i32) -> String {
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

fn parse_iso_section(
    section: &str,
    is_time: bool,
    sign: i64,
    months: &mut i64,
    days: &mut i64,
    seconds: &mut i64,
    nanos: &mut i64,
) -> Option<()> {
    let mut num_start = 0usize;
    let bytes = section.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let ch = bytes[idx] as char;
        if ch.is_ascii_alphabetic() {
            let num_str = &section[num_start..idx];
            if num_str.is_empty() {
                return None;
            }
            let (whole, frac_nanos) = parse_signed_number(num_str)?;
            let whole = whole.checked_mul(sign)?;
            let frac_nanos = frac_nanos.checked_mul(sign)?;
            match (is_time, ch.to_ascii_uppercase()) {
                (false, 'Y') => *months = months.checked_add(whole.checked_mul(12)?)?,
                (false, 'M') => *months = months.checked_add(whole)?,
                (false, 'W') => *days = days.checked_add(whole.checked_mul(7)?)?,
                (false, 'D') => *days = days.checked_add(whole)?,
                (true, 'H') => *seconds = seconds.checked_add(whole.checked_mul(3600)?)?,
                (true, 'M') => *seconds = seconds.checked_add(whole.checked_mul(60)?)?,
                (true, 'S') => {
                    *seconds = seconds.checked_add(whole)?;
                    *nanos = nanos.checked_add(frac_nanos)?;
                }
                _ => return None,
            }
            num_start = idx + 1;
        }
        idx += 1;
    }
    if num_start != section.len() {
        return None;
    }
    Some(())
}

fn parse_signed_number(text: &str) -> Option<(i64, i64)> {
    let (sign, body) = if let Some(rest) = text.strip_prefix('-') {
        (-1i64, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (1i64, rest)
    } else {
        (1i64, text)
    };
    if let Some((whole_str, frac_str)) = body.split_once(['.', ',']) {
        let whole = whole_str.parse::<i64>().ok()?;
        let mut padded = frac_str.chars().take(9).collect::<String>();
        while padded.len() < 9 {
            padded.push('0');
        }
        let frac = padded.parse::<i64>().ok()?;
        Some((whole.checked_mul(sign)?, frac.checked_mul(sign)?))
    } else {
        let whole = body.parse::<i64>().ok()?;
        Some((whole.checked_mul(sign)?, 0))
    }
}

fn arg_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Numeric(Numeric::Integer(v))) => Some(*v),
        Some(Value::Numeric(Numeric::Float(v))) => Some(f64::from(*v) as i64),
        _ => None,
    }
}

fn map_i64(map: &serde_json::Map<String, JsonValue>, key: &str) -> i64 {
    map.get(key).and_then(JsonValue::as_i64).unwrap_or(0)
}

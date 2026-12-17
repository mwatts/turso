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
                let years = map_f64(&map, "years");
                let quarters = map_f64(&map, "quarters");
                let months = map_f64(&map, "months");
                let weeks = map_f64(&map, "weeks");
                let days = map_f64(&map, "days");
                let hours = map_f64(&map, "hours");
                let minutes = map_f64(&map, "minutes");
                let seconds = map_f64(&map, "seconds");
                let millis = map_f64(&map, "milliseconds");
                let micros = map_f64(&map, "microseconds");
                let nanos = map_f64(&map, "nanoseconds");

                // Cascade fractional months via exact Gregorian average month
                // (365.2425 / 12 days = 2,629,746 seconds) per openCypher.
                let f_months = years * 12.0 + quarters * 3.0 + months;
                let whole_months = f_months.trunc() as i64;
                let month_rem_secs = (f_months - f_months.trunc()) * 2_629_746.0;

                let f_days = weeks * 7.0 + days + (month_rem_secs / 86_400.0).trunc();
                let whole_days = f_days.trunc() as i64;
                let day_rem_secs =
                    (f_days - f_days.trunc()) * 86_400.0 + (month_rem_secs % 86_400.0);

                let f_secs = hours * 3600.0
                    + minutes * 60.0
                    + seconds
                    + day_rem_secs
                    + millis * 1e-3
                    + micros * 1e-6
                    + nanos * 1e-9;
                let whole_secs = f_secs.trunc() as i64;
                let whole_nanos = ((f_secs - f_secs.trunc()) * 1e9).round() as i64;
                return Ok(Value::build_text(
                    Dur::normalize(whole_months, whole_days, whole_secs, whole_nanos).render(),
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
    let dur = compute_duration_between(&start, &end, mode)?;
    Ok(Value::build_text(dur.render()))
}

pub(super) fn try_temporal_add_or_sub(
    left: &str,
    right: &str,
    subtract: bool,
) -> Option<Result<Value>> {
    // Duration +/- Duration
    if let (Some(da), Some(db)) = (Dur::parse(left), Dur::parse(right)) {
        let sign = if subtract { -1 } else { 1 };
        return Some(Ok(Value::build_text(
            Dur::normalize(
                da.months + sign * db.months,
                da.days + sign * db.days,
                da.seconds + sign * db.seconds,
                da.nanos + sign * db.nanos,
            )
            .render(),
        )));
    }
    // Temporal +/- Duration
    if Dur::parse(right).is_some() && parse_temporal(left).is_ok() {
        let args = [
            Value::build_text(left.to_owned()),
            Value::build_text(right.to_owned()),
        ];
        return Some(if subtract {
            datetime_sub_duration(&args)
        } else {
            datetime_add_duration(&args)
        });
    }
    // Duration + Temporal (commutative addition only)
    if !subtract && Dur::parse(left).is_some() && parse_temporal(right).is_ok() {
        let args = [
            Value::build_text(right.to_owned()),
            Value::build_text(left.to_owned()),
        ];
        return Some(datetime_add_duration(&args));
    }
    None
}

pub(super) fn try_temporal_or_duration_get(raw: &str, prop: &str) -> Option<Result<Value>> {
    if Dur::parse(raw).is_some() {
        return Some(duration_get(&[
            Value::build_text(raw.to_owned()),
            Value::build_text(prop.to_owned()),
        ]));
    }
    if parse_temporal(raw).is_ok() {
        return Some(temporal_get(&[
            Value::build_text(raw.to_owned()),
            Value::build_text(prop.to_owned()),
        ]));
    }
    None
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
    let value = build_temporal_from_map(kind.as_str(), &map)?;
    Ok(Value::build_text(render_temporal(&value)))
}

pub(super) fn temporal_truncate(args: &[Value]) -> Result<Value> {
    // Accepts either (unit, value) or (kind, unit, value [, overrides_json]).
    let (kind_override, unit, raw, overrides_raw) = match args {
        [Value::Text(u), Value::Text(v)] => (None, u.as_str(), v.as_str(), None),
        [Value::Text(k), Value::Text(u), Value::Text(v)] => {
            (Some(k.as_str()), u.as_str(), v.as_str(), None)
        }
        [Value::Text(k), Value::Text(u), Value::Text(v), Value::Text(ov)] => {
            (Some(k.as_str()), u.as_str(), v.as_str(), Some(ov.as_str()))
        }
        _ => return Ok(Value::Null),
    };
    let temporal = parse_temporal(raw)?;
    let mut truncated = truncate_temporal(temporal, unit)?;
    if let Some(ov_json) = overrides_raw {
        let mut map: serde_json::Map<String, JsonValue> = serde_json::from_str(ov_json)
            .map_err(|_| cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid truncate overrides"))?;
        let base_str = render_temporal(&truncated);
        let key = match &truncated {
            Temporal::Date(_) => "date",
            Temporal::LocalTime(_) | Temporal::OffsetTime { .. } => "time",
            Temporal::LocalDateTime(_) | Temporal::ZonedDateTime { .. } => "datetime",
        };
        map.entry(key.to_owned())
            .or_insert_with(|| JsonValue::String(base_str));
        let target_kind = kind_override.unwrap_or(match &truncated {
            Temporal::Date(_) => "date",
            Temporal::LocalTime(_) => "localtime",
            Temporal::OffsetTime { .. } => "time",
            Temporal::LocalDateTime(_) => "localdatetime",
            Temporal::ZonedDateTime { .. } => "datetime",
        });
        truncated = build_temporal_from_map(target_kind, &map)?;
    } else if let Some(target_kind) = kind_override {
        truncated = coerce_temporal_kind(target_kind, truncated)?;
    }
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
        "weekyear" => Ok(date.map_or(Value::Null, |d| {
            Value::from_i64(i64::from(d.iso_week().year()))
        })),
        "quarter" => Ok(date.map_or(Value::Null, |d| {
            Value::from_i64(i64::from((d.month() - 1) / 3 + 1))
        })),
        "dayofquarter" => Ok(date.map_or(Value::Null, |d| {
            let q_start_month = (d.month() - 1) / 3 * 3 + 1;
            let q_start = NaiveDate::from_ymd_opt(d.year(), q_start_month, 1)
                .expect("quarter start date is valid");
            Value::from_i64(i64::from(d.ordinal() - q_start.ordinal() + 1))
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
            "weekyear" => NaiveDate::from_isoywd_opt(d.iso_week().year(), 1, chrono::Weekday::Mon),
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
            "millennium" | "century" | "decade" | "year" | "weekyear" | "quarter" | "month"
            | "week" | "day" => Some(zero_time),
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

fn build_temporal_from_map(
    kind: &str,
    map: &serde_json::Map<String, JsonValue>,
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

    let inherited_date = base_d
        .as_ref()
        .and_then(extract_date)
        .or_else(|| base_dt.as_ref().and_then(extract_date));
    let inherited_time = base_t
        .as_ref()
        .and_then(extract_time)
        .or_else(|| base_dt.as_ref().and_then(extract_time));
    let inherited_zone = base_t
        .as_ref()
        .and_then(extract_zone)
        .or_else(|| base_dt.as_ref().and_then(extract_zone));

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
            let offset_secs = match tz_str {
                Some(spec) => {
                    resolve_offset_or_zero(Some(spec), NaiveDateTime::new(default_date, time))?
                }
                None => inherited_zone.map_or(0, |(off, _)| off),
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
            let (offset_secs, zone_name) = match tz_str {
                Some(spec) => resolve_zone(Some(spec), local)?,
                None => inherited_zone.unwrap_or((0, None)),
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

    if let Some(week) = opt_map_i64(map, "week") {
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
        let us = opt_map_i64(map, "microsecond").map_or(0, |v| v as u64);
        let ns = opt_map_i64(map, "nanosecond").map_or(0, |v| v as u64);
        (ms * 1_000_000 + us * 1_000 + ns) as u32
    } else {
        inherited.map_or(0, |t| t.nanosecond())
    };
    NaiveTime::from_hms_nano_opt(hour, minute, second, nano)
        .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "invalid time components"))
}

fn coerce_temporal_kind(kind: &str, temporal: Temporal) -> Result<Temporal> {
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

fn compute_duration_between(start: &Temporal, end: &Temporal, mode: &str) -> Result<Dur> {
    let mode_lc = mode.to_ascii_lowercase();
    let start_date = extract_temporal_date(start);
    let end_date = extract_temporal_date(end);

    if mode_lc == "seconds" || mode_lc == "inseconds" {
        if start_date.is_none() || end_date.is_none() {
            let (sa, na) = extract_time_secs_nanos(start);
            let (sb, nb) = extract_time_secs_nanos(end);
            return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
        }
        let (sa, na) = temporal_epoch_secs_nanos(start)?;
        let (sb, nb) = temporal_epoch_secs_nanos(end)?;
        return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
    }
    if mode_lc == "days" || mode_lc == "indays" {
        if let (Some(da), Some(db)) = (start_date, end_date) {
            return Ok(Dur::normalize(0, (db - da).num_days(), 0, 0));
        }
        return Ok(Dur::default());
    }
    if mode_lc == "months" || mode_lc == "inmonths" {
        if let (Some(da), Some(db)) = (start_date, end_date) {
            let mut months = i64::from(db.year() - da.year()) * 12
                + i64::from(db.month() as i32 - da.month() as i32);
            if months > 0 && db.day() < da.day() {
                months -= 1;
            } else if months < 0 && db.day() > da.day() {
                months += 1;
            }
            return Ok(Dur::normalize(months, 0, 0, 0));
        }
        return Ok(Dur::default());
    }
    // Default `between` mode:
    // 1. If either side is time-only (no date), compare time-of-day only.
    let (Some(da), Some(db)) = (start_date, end_date) else {
        let (sa, na) = extract_time_secs_nanos(start);
        let (sb, nb) = extract_time_secs_nanos(end);
        return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
    };
    // 2. Both have dates: compute calendar months + remaining days + time diff,
    // borrowing/carrying days so days and sub-day time share the same sign.
    let (ta_s, ta_ns) = extract_time_secs_nanos(start);
    let (tb_s, tb_ns) = extract_time_secs_nanos(end);
    let mut time_ns =
        i128::from(tb_s - ta_s) * i128::from(NANOS_PER_SECOND) + i128::from(tb_ns - ta_ns);
    let mut months =
        i64::from(db.year() - da.year()) * 12 + i64::from(db.month() as i32 - da.month() as i32);
    let shifted = add_months_days(da, months, 0)?;
    let mut days = (db - shifted).num_days();
    let day_ns = 86_400i128 * i128::from(NANOS_PER_SECOND);
    let forward = (db > da) || (db == da && time_ns >= 0);
    if forward {
        if time_ns < 0 {
            days -= 1;
            time_ns += day_ns;
        }
        if months > 0 && days < 0 {
            months -= 1;
            let shifted2 = add_months_days(da, months, 0)?;
            days = (db - shifted2).num_days()
                - if tb_s < ta_s || (tb_s == ta_s && tb_ns < ta_ns) {
                    1
                } else {
                    0
                };
        }
    } else {
        if time_ns > 0 {
            days += 1;
            time_ns -= day_ns;
        }
        if months < 0 && days > 0 {
            months += 1;
            let shifted2 = add_months_days(da, months, 0)?;
            days = (db - shifted2).num_days()
                + if tb_s > ta_s || (tb_s == ta_s && tb_ns > ta_ns) {
                    1
                } else {
                    0
                };
        }
    }
    let rem_secs = (time_ns / i128::from(NANOS_PER_SECOND)) as i64;
    let rem_nanos = (time_ns % i128::from(NANOS_PER_SECOND)) as i64;
    Ok(Dur::normalize(months, days, rem_secs, rem_nanos))
}

fn map_f64(map: &serde_json::Map<String, JsonValue>, key: &str) -> f64 {
    map.get(key).and_then(JsonValue::as_f64).unwrap_or(0.0)
}

fn extract_time_secs_nanos(t: &Temporal) -> (i64, i64) {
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

fn extract_temporal_date(t: &Temporal) -> Option<NaiveDate> {
    match t {
        Temporal::Date(d) => Some(*d),
        Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => Some(dt.date()),
        _ => None,
    }
}

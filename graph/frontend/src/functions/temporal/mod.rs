//! Pure-Rust Cypher/GQL temporal and duration functions backed by `chrono`
//! and `turso_pg_tz` (sharing the PostgreSQL frontend's bundled IANA database).

mod duration;
mod parse;

use std::cell::Cell;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use serde_json::Value as JsonValue;
use turso_core::{Result, Value};

thread_local! {
    static STATEMENT_CLOCK: Cell<Option<DateTime<Utc>>> = const { Cell::new(None) };
}

/// RAII guard pinning 0-arg temporal clock functions (`datetime()`, `date()`,
/// `time()`, `localtime()`, `localdatetime()`) to one instant per query.
pub(crate) struct StatementClockGuard {
    prev: Option<DateTime<Utc>>,
}

impl Drop for StatementClockGuard {
    fn drop(&mut self) {
        STATEMENT_CLOCK.with(|cell| cell.set(self.prev));
    }
}

pub(crate) fn enter_statement_clock() -> StatementClockGuard {
    let now = Utc::now();
    let prev = STATEMENT_CLOCK.with(|cell| cell.replace(Some(now)));
    StatementClockGuard { prev }
}

fn current_statement_utc_now() -> DateTime<Utc> {
    STATEMENT_CLOCK
        .with(|cell| cell.get())
        .unwrap_or_else(Utc::now)
}

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION};

use duration::{add_months_days, parse_dur, Dur};
pub(super) use duration::{
    duration_add, duration_between, duration_get, duration_make, duration_neg, duration_parse,
    try_duration_scale,
};
use parse::{
    build_temporal_from_map, build_temporal_from_map_with_tz_mode, coerce_temporal_kind,
    parse_temporal, parse_temporal_kind, render_offset, render_temporal, resolve_zone,
    resolve_zone_at_utc, temporal_epoch_secs_nanos,
};

#[derive(Debug, Clone)]
pub(super) enum Temporal {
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
        truncated = build_temporal_from_map_with_tz_mode(target_kind, &map, false)?;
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
        "dayofweek" | "weekday" => Ok(date.map_or(Value::Null, |d| {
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
        "offsetminutes" => match temporal {
            Temporal::OffsetTime { offset_secs, .. }
            | Temporal::ZonedDateTime { offset_secs, .. } => {
                Ok(Value::from_i64(i64::from(offset_secs) / 60))
            }
            _ => Ok(Value::Null),
        },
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
        Some(Value::Null) => return Ok(Value::Null),
        Some(Value::Text(z)) => {
            let trimmed = z.as_str().trim();
            if trimmed.starts_with('{') {
                if let Ok(JsonValue::Object(map)) = serde_json::from_str::<JsonValue>(trimmed) {
                    match map.get("timezone") {
                        Some(JsonValue::Null) => return Ok(Value::Null),
                        Some(JsonValue::String(tz)) => Some(tz.clone()),
                        _ => None,
                    }
                } else {
                    Some(trimmed.to_owned())
                }
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => None,
    };
    let now_utc = current_statement_utc_now();
    let utc_secs = now_utc.timestamp();
    let sub_nanos = now_utc.timestamp_subsec_nanos();
    let (offset_secs, zone_name) = match tz_name.as_deref() {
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

/// Compares two temporal strings under OpenCypher ordering semantics (`<`, `<=`,
/// `>`, `>=`).
///
/// Returns `None` if either operand is not a temporal value, `Some(None)` if
/// both are temporal values of incompatible types, and `Some(Some(ord))` when
/// comparable.
pub(super) fn try_temporal_cmp(left: &str, right: &str) -> Option<Option<std::cmp::Ordering>> {
    let a = parse_temporal(left).ok()?;
    let b = parse_temporal(right).ok()?;
    let ord = match (a, b) {
        (Temporal::Date(da), Temporal::Date(db)) => Some(da.cmp(&db)),
        (Temporal::LocalTime(ta), Temporal::LocalTime(tb)) => Some(ta.cmp(&tb)),
        (Temporal::LocalDateTime(da), Temporal::LocalDateTime(db)) => Some(da.cmp(&db)),
        (
            Temporal::OffsetTime {
                time: ta,
                offset_secs: oa,
            },
            Temporal::OffsetTime {
                time: tb,
                offset_secs: ob,
            },
        ) => {
            let ua = i64::from(ta.num_seconds_from_midnight()) - i64::from(oa);
            let ub = i64::from(tb.num_seconds_from_midnight()) - i64::from(ob);
            Some(
                ua.cmp(&ub)
                    .then_with(|| ta.nanosecond().cmp(&tb.nanosecond())),
            )
        }
        (
            Temporal::ZonedDateTime {
                local: da,
                offset_secs: oa,
                ..
            },
            Temporal::ZonedDateTime {
                local: db,
                offset_secs: ob,
                ..
            },
        ) => {
            let ua = da.and_utc().timestamp() - i64::from(oa);
            let ub = db.and_utc().timestamp() - i64::from(ob);
            Some(ua.cmp(&ub).then_with(|| {
                da.and_utc()
                    .timestamp_subsec_nanos()
                    .cmp(&db.and_utc().timestamp_subsec_nanos())
            }))
        }
        _ => None,
    };
    Some(ord)
}

/// Encodes a Cypher temporal string into a prefix-free sortable byte key
/// implementing OpenCypher total ordering (instant order for zoned types,
/// calendar/clock order for local types).
pub(super) fn try_temporal_sort_key(raw: &str) -> Option<Vec<u8>> {
    let parsed = parse_temporal(raw).ok()?;
    let mut out = Vec::with_capacity(20);
    match parsed {
        Temporal::ZonedDateTime {
            local, offset_secs, ..
        } => {
            out.push(0x09);
            let utc_secs = local.and_utc().timestamp() - i64::from(offset_secs);
            out.extend_from_slice(&((utc_secs as u64) ^ (1u64 << 63)).to_be_bytes());
            out.extend_from_slice(&local.and_utc().timestamp_subsec_nanos().to_be_bytes());
            out.extend_from_slice(&((offset_secs as u32) ^ (1u32 << 31)).to_be_bytes());
        }
        Temporal::LocalDateTime(dt) => {
            out.push(0x0A);
            let secs = dt.and_utc().timestamp();
            out.extend_from_slice(&((secs as u64) ^ (1u64 << 63)).to_be_bytes());
            out.extend_from_slice(&dt.and_utc().timestamp_subsec_nanos().to_be_bytes());
        }
        Temporal::OffsetTime { time, offset_secs } => {
            out.push(0x0B);
            let utc_secs = i64::from(time.num_seconds_from_midnight()) - i64::from(offset_secs);
            out.extend_from_slice(&((utc_secs as u64) ^ (1u64 << 63)).to_be_bytes());
            out.extend_from_slice(&time.nanosecond().to_be_bytes());
            out.extend_from_slice(&((offset_secs as u32) ^ (1u32 << 31)).to_be_bytes());
        }
        Temporal::LocalTime(time) => {
            out.push(0x0C);
            out.extend_from_slice(&time.num_seconds_from_midnight().to_be_bytes());
            out.extend_from_slice(&time.nanosecond().to_be_bytes());
        }
        Temporal::Date(date) => {
            out.push(0x0D);
            let days = date.num_days_from_ce();
            out.extend_from_slice(&((days as u32) ^ (1u32 << 31)).to_be_bytes());
        }
    }
    Some(out)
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
            let shifted = add_months_days(date, months, days + secs / 86_400)?;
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

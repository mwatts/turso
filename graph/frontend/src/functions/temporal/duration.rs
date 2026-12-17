//! ISO-8601 duration representation, parsing, arithmetic, and `duration.between`.

use chrono::{Datelike, NaiveDate, Timelike};
use serde_json::Value as JsonValue;
use turso_core::{Result, Value};

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION};

use super::parse::{
    arg_i64, extract_temporal_date, extract_time_secs_nanos, map_f64, parse_temporal,
    temporal_epoch_secs_nanos,
};
use super::Temporal;

pub(super) const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// Four-component Cypher duration: months, days, seconds, and nanoseconds do
/// not implicitly roll across unit boundaries (`P1DT25H` preserves 1 day + 25h).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Dur {
    pub(super) months: i64,
    pub(super) days: i64,
    pub(super) seconds: i64,
    pub(super) nanos: i64,
}

impl Dur {
    pub(super) fn normalize(months: i64, days: i64, seconds: i64, nanos: i64) -> Self {
        let total_nanos = i128::from(seconds) * i128::from(NANOS_PER_SECOND) + i128::from(nanos);
        let norm_secs = total_nanos.div_euclid(i128::from(NANOS_PER_SECOND)) as i64;
        let norm_nanos = total_nanos.rem_euclid(i128::from(NANOS_PER_SECOND)) as i64;
        Self {
            months,
            days,
            seconds: norm_secs,
            nanos: norm_nanos,
        }
    }

    pub(super) fn render(self) -> String {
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

    pub(super) fn parse(text: &str) -> Option<Self> {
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
        // Alternative ISO-8601 duration format: `PYYYY-MM-DD[THH:MM:SS[.fff]]`.
        if rest.contains('-') && !rest.ends_with(['Y', 'M', 'W', 'D', 'H', 'S']) {
            if let Some(alt) = parse_iso_alt_duration(rest, sign) {
                return Some(alt);
            }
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

pub(in crate::functions) fn duration_make(args: &[Value]) -> Result<Value> {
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

pub(in crate::functions) fn duration_parse(args: &[Value]) -> Result<Value> {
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

pub(in crate::functions) fn duration_get(args: &[Value]) -> Result<Value> {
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
    let trunc_secs = (total_nanos / i128::from(NANOS_PER_SECOND)) as i64;
    let val = match field.as_str().to_ascii_lowercase().as_str() {
        "years" => dur.months / 12,
        "quarters" => dur.months / 3,
        "quartersofyear" => (dur.months % 12) / 3,
        "monthsofquarter" => dur.months % 3,
        "months" => dur.months,
        "monthsofyear" => dur.months % 12,
        "weeks" => dur.days / 7,
        "days" => dur.days,
        "daysofweek" => dur.days % 7,
        "hours" => trunc_secs / 3600,
        "minutes" => trunc_secs / 60,
        "minutesofhour" => (trunc_secs / 60) % 60,
        "seconds" => dur.seconds,
        "secondsofminute" => trunc_secs % 60,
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

pub(in crate::functions) fn duration_add(args: &[Value]) -> Result<Value> {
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

pub(in crate::functions) fn duration_neg(args: &[Value]) -> Result<Value> {
    let Some(Value::Text(raw)) = args.first() else {
        return Ok(Value::Null);
    };
    let d = parse_dur(raw.as_str())?;
    Ok(Value::build_text(
        Dur::normalize(-d.months, -d.days, -d.seconds, -d.nanos).render(),
    ))
}

pub(in crate::functions) fn try_duration_scale(raw: &str, factor: f64) -> Option<Result<Value>> {
    let dur = Dur::parse(raw)?;
    if !factor.is_finite() {
        return Some(Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "duration scale factor must be finite",
        )));
    }
    let m_f = (dur.months as f64) * factor;
    let whole_m = m_f.trunc() as i64;
    let rem_m = m_f - (whole_m as f64);
    let d_f = (dur.days as f64) * factor + rem_m * (2_629_746.0 / 86_400.0);
    let whole_d = d_f.trunc() as i64;
    let rem_d = d_f - (whole_d as f64);
    let s_f = (dur.seconds as f64) * factor + rem_d * 86_400.0;
    let whole_s = s_f.trunc() as i64;
    let rem_s = s_f - (whole_s as f64);
    let total_ns = ((dur.nanos as f64) * factor + rem_s * 1_000_000_000.0).trunc() as i64;
    Some(Ok(Value::build_text(
        Dur::normalize(whole_m, whole_d, whole_s, total_ns).render(),
    )))
}

pub(in crate::functions) fn duration_between(args: &[Value]) -> Result<Value> {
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

pub(super) fn add_months_days(date: NaiveDate, months: i64, days: i64) -> Result<NaiveDate> {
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

pub(super) fn parse_dur(raw: &str) -> Result<Dur> {
    Dur::parse(raw).ok_or_else(|| {
        cypher_limbo_error(STATUS_DATA_EXCEPTION, format!("invalid duration `{raw}`"))
    })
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
                (false, 'Y') => {
                    *months = months.checked_add(whole.checked_mul(12)?)?;
                    if frac_nanos != 0 {
                        let frac_months_ns = i128::from(frac_nanos) * 12;
                        let extra_m = (frac_months_ns / i128::from(NANOS_PER_SECOND)) as i64;
                        let rem_m_ns = frac_months_ns % i128::from(NANOS_PER_SECOND);
                        *months = months.checked_add(extra_m)?;
                        add_fractional_days(
                            rem_m_ns * 30_436_875 / 1_000_000,
                            days,
                            seconds,
                            nanos,
                        )?;
                    }
                }
                (false, 'M') => {
                    *months = months.checked_add(whole)?;
                    if frac_nanos != 0 {
                        add_fractional_days(
                            i128::from(frac_nanos) * 30_436_875 / 1_000_000,
                            days,
                            seconds,
                            nanos,
                        )?;
                    }
                }
                (false, 'W') => {
                    *days = days.checked_add(whole.checked_mul(7)?)?;
                    if frac_nanos != 0 {
                        add_fractional_days(i128::from(frac_nanos) * 7, days, seconds, nanos)?;
                    }
                }
                (false, 'D') => {
                    *days = days.checked_add(whole)?;
                    if frac_nanos != 0 {
                        add_fractional_days(i128::from(frac_nanos), days, seconds, nanos)?;
                    }
                }
                (true, 'H') => {
                    *seconds = seconds.checked_add(whole.checked_mul(3600)?)?;
                    if frac_nanos != 0 {
                        let total_ns = i128::from(frac_nanos) * 3600;
                        *seconds = seconds
                            .checked_add((total_ns / i128::from(NANOS_PER_SECOND)) as i64)?;
                        *nanos =
                            nanos.checked_add((total_ns % i128::from(NANOS_PER_SECOND)) as i64)?;
                    }
                }
                (true, 'M') => {
                    *seconds = seconds.checked_add(whole.checked_mul(60)?)?;
                    if frac_nanos != 0 {
                        let total_ns = i128::from(frac_nanos) * 60;
                        *seconds = seconds
                            .checked_add((total_ns / i128::from(NANOS_PER_SECOND)) as i64)?;
                        *nanos =
                            nanos.checked_add((total_ns % i128::from(NANOS_PER_SECOND)) as i64)?;
                    }
                }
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

fn add_fractional_days(
    day_nanos: i128,
    days: &mut i64,
    seconds: &mut i64,
    nanos: &mut i64,
) -> Option<()> {
    let whole_d = (day_nanos / i128::from(NANOS_PER_SECOND)) as i64;
    let rem_d_ns = day_nanos % i128::from(NANOS_PER_SECOND);
    let total_sec_ns = rem_d_ns * 86_400;
    *days = days.checked_add(whole_d)?;
    *seconds = seconds.checked_add((total_sec_ns / i128::from(NANOS_PER_SECOND)) as i64)?;
    *nanos = nanos.checked_add((total_sec_ns % i128::from(NANOS_PER_SECOND)) as i64)?;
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

fn compute_duration_between(start: &Temporal, end: &Temporal, mode: &str) -> Result<Dur> {
    let mode_lc = mode.to_ascii_lowercase();
    let start_date = extract_temporal_date(start);
    let end_date = extract_temporal_date(end);
    let has_zone = |t: &Temporal| {
        matches!(
            t,
            Temporal::OffsetTime { .. } | Temporal::ZonedDateTime { .. }
        )
    };
    let both_zoned = has_zone(start) && has_zone(end);
    let wall_time = |t: &Temporal| -> (i64, i64) {
        if both_zoned {
            extract_time_secs_nanos(t)
        } else {
            match t {
                Temporal::Date(_) => (0, 0),
                Temporal::LocalTime(tm) | Temporal::OffsetTime { time: tm, .. } => (
                    i64::from(tm.num_seconds_from_midnight()),
                    i64::from(tm.nanosecond()),
                ),
                Temporal::LocalDateTime(dt) | Temporal::ZonedDateTime { local: dt, .. } => (
                    i64::from(dt.time().num_seconds_from_midnight()),
                    i64::from(dt.time().nanosecond()),
                ),
            }
        }
    };

    if mode_lc == "seconds" || mode_lc == "inseconds" {
        if let (
            Temporal::ZonedDateTime {
                local: la,
                zone_name: Some(tz),
                ..
            },
            other,
        ) = (start, end)
        {
            if !has_zone(other) {
                let other_local = match other {
                    Temporal::LocalDateTime(lb) => *lb,
                    Temporal::Date(db) => db.and_hms_opt(0, 0, 0).expect("midnight is valid"),
                    Temporal::LocalTime(tb) => la.date().and_time(*tb),
                    _ => unreachable!(),
                };
                let (other_off, _) = super::parse::resolve_zone(Some(tz.as_str()), other_local)?;
                let promoted = Temporal::ZonedDateTime {
                    local: other_local,
                    offset_secs: other_off,
                    zone_name: Some(tz.clone()),
                };
                let (sa, na) = temporal_epoch_secs_nanos(start)?;
                let (sb, nb) = temporal_epoch_secs_nanos(&promoted)?;
                return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
            }
        }
        if let (
            other,
            Temporal::ZonedDateTime {
                local: lb,
                zone_name: Some(tz),
                ..
            },
        ) = (start, end)
        {
            if !has_zone(other) {
                let other_local = match other {
                    Temporal::LocalDateTime(la) => *la,
                    Temporal::Date(da) => da.and_hms_opt(0, 0, 0).expect("midnight is valid"),
                    Temporal::LocalTime(ta) => lb.date().and_time(*ta),
                    _ => unreachable!(),
                };
                let (other_off, _) = super::parse::resolve_zone(Some(tz.as_str()), other_local)?;
                let promoted = Temporal::ZonedDateTime {
                    local: other_local,
                    offset_secs: other_off,
                    zone_name: Some(tz.clone()),
                };
                let (sa, na) = temporal_epoch_secs_nanos(&promoted)?;
                let (sb, nb) = temporal_epoch_secs_nanos(end)?;
                return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
            }
        }
        if start_date.is_none() || end_date.is_none() {
            let (sa, na) = wall_time(start);
            let (sb, nb) = wall_time(end);
            return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
        }
        if both_zoned {
            let (sa, na) = temporal_epoch_secs_nanos(start)?;
            let (sb, nb) = temporal_epoch_secs_nanos(end)?;
            return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
        }
        let (da, db) = (start_date.unwrap(), end_date.unwrap());
        let (sa, na) = wall_time(start);
        let (sb, nb) = wall_time(end);
        let total_secs = (db - da).num_days() * 86_400 + (sb - sa);
        return Ok(Dur::normalize(0, 0, total_secs, nb - na));
    }
    if mode_lc == "days" || mode_lc == "indays" {
        if let (Some(da), Some(db)) = (start_date, end_date) {
            let (ta_s, ta_ns) = wall_time(start);
            let (tb_s, tb_ns) = wall_time(end);
            let time_ns =
                i128::from(tb_s - ta_s) * i128::from(NANOS_PER_SECOND) + i128::from(tb_ns - ta_ns);
            let mut days = (db - da).num_days();
            if days > 0 && time_ns < 0 {
                days -= 1;
            } else if days < 0 && time_ns > 0 {
                days += 1;
            }
            return Ok(Dur::normalize(0, days, 0, 0));
        }
        return Ok(Dur::default());
    }
    if mode_lc == "months" || mode_lc == "inmonths" {
        if let (Some(da), Some(db)) = (start_date, end_date) {
            let (ta_s, ta_ns) = wall_time(start);
            let (tb_s, tb_ns) = wall_time(end);
            let time_ns =
                i128::from(tb_s - ta_s) * i128::from(NANOS_PER_SECOND) + i128::from(tb_ns - ta_ns);
            let mut months = i64::from(db.year() - da.year()) * 12
                + i64::from(db.month() as i32 - da.month() as i32);
            if months > 0 && (db.day() < da.day() || (db.day() == da.day() && time_ns < 0)) {
                months -= 1;
            } else if months < 0 && (db.day() > da.day() || (db.day() == da.day() && time_ns > 0)) {
                months += 1;
            }
            return Ok(Dur::normalize(months, 0, 0, 0));
        }
        return Ok(Dur::default());
    }
    // Default `between` mode:
    // 1. If either side is time-only (no date), compare time-of-day only.
    let (Some(da), Some(db)) = (start_date, end_date) else {
        let (sa, na) = wall_time(start);
        let (sb, nb) = wall_time(end);
        return Ok(Dur::normalize(0, 0, sb - sa, nb - na));
    };
    // 2. Both have dates: compute calendar months + remaining days + time diff,
    // borrowing/carrying days so days and sub-day time share the same sign.
    let (ta_s, ta_ns) = wall_time(start);
    let (tb_s, tb_ns) = wall_time(end);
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

fn parse_iso_alt_duration(body: &str, sign: i64) -> Option<Dur> {
    let (date_str, time_opt) = match body.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (body, None),
    };
    let d_parts: Vec<&str> = date_str.split('-').collect();
    if d_parts.len() != 3 {
        return None;
    }
    let y: i64 = d_parts[0].parse().ok()?;
    let m: i64 = d_parts[1].parse().ok()?;
    let d: i64 = d_parts[2].parse().ok()?;
    let mut seconds = 0i64;
    let mut nanos = 0i64;
    if let Some(t_str) = time_opt {
        let t_parts: Vec<&str> = t_str.split(':').collect();
        if t_parts.len() != 3 {
            return None;
        }
        let hh: i64 = t_parts[0].parse().ok()?;
        let mm: i64 = t_parts[1].parse().ok()?;
        let (ss, frac_ns) = if let Some((s_int, s_frac)) = t_parts[2].split_once('.') {
            let s_val: i64 = s_int.parse().ok()?;
            let mut padded = s_frac.chars().take(9).collect::<String>();
            while padded.len() < 9 {
                padded.push('0');
            }
            let ns: i64 = padded.parse().ok()?;
            (s_val, ns)
        } else {
            (t_parts[2].parse::<i64>().ok()?, 0)
        };
        seconds = hh * 3600 + mm * 60 + ss;
        nanos = frac_ns;
    }
    Some(Dur::normalize(
        sign * (y * 12 + m),
        sign * d,
        sign * seconds,
        sign * nanos,
    ))
}

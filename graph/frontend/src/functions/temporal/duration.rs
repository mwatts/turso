//! ISO-8601 duration representation, parsing, arithmetic, and `duration.between`.

use chrono::{Datelike, NaiveDate};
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
        let extra_secs = nanos / NANOS_PER_SECOND;
        let rem_nanos = nanos % NANOS_PER_SECOND;
        Self {
            months,
            days,
            seconds: seconds.saturating_add(extra_secs),
            nanos: rem_nanos,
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

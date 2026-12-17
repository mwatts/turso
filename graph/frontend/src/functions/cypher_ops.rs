//! Polymorphic Cypher runtime operators and string helpers on `turso_core::Value`.

use serde_json::Value as JsonValue;
use turso_core::{Numeric, Result, Value};

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION, STATUS_DIVISION_BY_ZERO};

pub(super) fn cypher_raise(args: &[Value]) -> Result<Value> {
    let message = match args.first() {
        Some(Value::Text(text)) => text.as_str().to_owned(),
        Some(other) => other.to_string(),
        None => "cypher runtime error".to_owned(),
    };
    let code = match args.get(1) {
        Some(Value::Text(text)) if text.as_str() == STATUS_DIVISION_BY_ZERO => {
            STATUS_DIVISION_BY_ZERO
        }
        _ => STATUS_DATA_EXCEPTION,
    };
    Err(cypher_limbo_error(code, message))
}

pub(super) fn cypher_equals(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    if matches!(left, Value::Numeric(Numeric::Float(f)) if f64::from(*f).is_nan())
        || matches!(right, Value::Numeric(Numeric::Float(f)) if f64::from(*f).is_nan())
    {
        return Ok(Value::from_i64(0));
    }
    let left_json = to_comparison_json(left);
    let right_json = to_comparison_json(right);
    match deep_equal(&left_json, &right_json) {
        Some(true) => Ok(Value::from_i64(1)),
        Some(false) => Ok(Value::from_i64(0)),
        None => Ok(Value::Null),
    }
}

pub(super) fn cypher_add(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Numeric(Numeric::Integer(a)), Value::Numeric(Numeric::Integer(b))) => a
            .checked_add(*b)
            .map(Value::from_i64)
            .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "integer overflow in +")),
        (Value::Numeric(a), Value::Numeric(b)) => {
            Ok(Value::from_f64(numeric_f64(*a) + numeric_f64(*b)))
        }
        (Value::Text(a), Value::Text(b)) => {
            if let Some(res) =
                super::temporal::try_temporal_add_or_sub(a.as_str(), b.as_str(), false)
            {
                return res;
            }
            if let (Some(JsonValue::Array(mut la)), Some(JsonValue::Array(rb))) = (
                parse_json_container(a.as_str()),
                parse_json_container(b.as_str()),
            ) {
                la.extend(rb);
                return Ok(render_json(&JsonValue::Array(la)));
            }
            if let Some(JsonValue::Array(mut la)) = parse_json_container(a.as_str()) {
                la.push(JsonValue::String(b.as_str().to_owned()));
                return Ok(render_json(&JsonValue::Array(la)));
            }
            if let Some(JsonValue::Array(rb)) = parse_json_container(b.as_str()) {
                let mut out = Vec::with_capacity(rb.len() + 1);
                out.push(JsonValue::String(a.as_str().to_owned()));
                out.extend(rb);
                return Ok(render_json(&JsonValue::Array(out)));
            }
            Ok(Value::build_text(format!("{}{}", a.as_str(), b.as_str())))
        }
        (Value::Text(a), other) => {
            if let Some(JsonValue::Array(mut list)) = parse_json_container(a.as_str()) {
                list.push(to_comparison_json(other));
                return Ok(render_json(&JsonValue::Array(list)));
            }
            Ok(Value::build_text(format!(
                "{}{}",
                a.as_str(),
                format_scalar(other)
            )))
        }
        (other, Value::Text(b)) => {
            if let Some(JsonValue::Array(list)) = parse_json_container(b.as_str()) {
                let mut out = Vec::with_capacity(list.len() + 1);
                out.push(to_comparison_json(other));
                out.extend(list);
                return Ok(render_json(&JsonValue::Array(out)));
            }
            Ok(Value::build_text(format!(
                "{}{}",
                format_scalar(other),
                b.as_str()
            )))
        }
        (Value::Blob(_), Value::Blob(_)) => try_vector_elemwise(left, right, |a, b| a + b),
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "incompatible operand types for +",
        )),
    }
}

pub(super) fn cypher_sub(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Numeric(Numeric::Integer(a)), Value::Numeric(Numeric::Integer(b))) => a
            .checked_sub(*b)
            .map(Value::from_i64)
            .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "integer overflow in -")),
        (Value::Numeric(a), Value::Numeric(b)) => {
            Ok(Value::from_f64(numeric_f64(*a) - numeric_f64(*b)))
        }
        (Value::Text(a), Value::Text(b)) => {
            if let Some(res) =
                super::temporal::try_temporal_add_or_sub(a.as_str(), b.as_str(), true)
            {
                return res;
            }
            Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "incompatible operand types for -",
            ))
        }
        (Value::Blob(_), Value::Blob(_)) => try_vector_elemwise(left, right, |a, b| a - b),
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "incompatible operand types for -",
        )),
    }
}

pub(super) fn cypher_concat(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Text(a), Value::Text(b)) => {
            match (
                parse_json_container(a.as_str()),
                parse_json_container(b.as_str()),
            ) {
                (Some(JsonValue::Array(mut la)), Some(JsonValue::Array(rb))) => {
                    la.extend(rb);
                    Ok(render_json(&JsonValue::Array(la)))
                }
                (Some(JsonValue::Array(mut la)), None) => {
                    la.push(JsonValue::String(b.as_str().to_owned()));
                    Ok(render_json(&JsonValue::Array(la)))
                }
                (None, Some(JsonValue::Array(rb))) => {
                    let mut out = Vec::with_capacity(rb.len() + 1);
                    out.push(JsonValue::String(a.as_str().to_owned()));
                    out.extend(rb);
                    Ok(render_json(&JsonValue::Array(out)))
                }
                _ => Ok(Value::build_text(format!("{}{}", a.as_str(), b.as_str()))),
            }
        }
        (Value::Text(a), other) => {
            if let Some(JsonValue::Array(mut list)) = parse_json_container(a.as_str()) {
                list.push(to_comparison_json(other));
                Ok(render_json(&JsonValue::Array(list)))
            } else {
                Ok(Value::build_text(format!(
                    "{}{}",
                    a.as_str(),
                    format_scalar(other)
                )))
            }
        }
        (other, Value::Text(b)) => {
            if let Some(JsonValue::Array(list)) = parse_json_container(b.as_str()) {
                let mut out = Vec::with_capacity(list.len() + 1);
                out.push(to_comparison_json(other));
                out.extend(list);
                Ok(render_json(&JsonValue::Array(out)))
            } else {
                Ok(Value::build_text(format!(
                    "{}{}",
                    format_scalar(other),
                    b.as_str()
                )))
            }
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "incompatible operand types for concatenation",
        )),
    }
}

pub(super) fn cypher_mul(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Numeric(Numeric::Integer(a)), Value::Numeric(Numeric::Integer(b))) => Ok(a
            .checked_mul(*b)
            .map(Value::from_i64)
            .unwrap_or_else(|| Value::from_f64((*a as f64) * (*b as f64)))),
        (Value::Numeric(a), Value::Numeric(b)) => {
            Ok(Value::from_f64(numeric_f64(*a) * numeric_f64(*b)))
        }
        (Value::Text(dur_raw), Value::Numeric(factor))
        | (Value::Numeric(factor), Value::Text(dur_raw)) => {
            if let Some(res) =
                super::temporal::try_duration_scale(dur_raw.as_str(), numeric_f64(*factor))
            {
                return res;
            }
            Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "incompatible operand types for *",
            ))
        }
        (Value::Blob(_), Value::Blob(_)) => try_vector_elemwise(left, right, |a, b| a * b),
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "incompatible operand types for *",
        )),
    }
}

fn try_vector_elemwise(left: &Value, right: &Value, op: impl Fn(f32, f32) -> f32) -> Result<Value> {
    use turso_core::vector::vector_types::VectorType;
    let va = turso_core::vector::operations::convert::vector_convert(
        turso_core::vector::parse_vector(left, None)?,
        VectorType::Float32Dense,
    )?;
    let vb = turso_core::vector::operations::convert::vector_convert(
        turso_core::vector::parse_vector(right, None)?,
        VectorType::Float32Dense,
    )?;
    let sa = va.as_f32_slice();
    let sb = vb.as_f32_slice();
    if sa.len() != sb.len() {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("vector dimension mismatch: {} vs {}", sa.len(), sb.len()),
        ));
    }
    let out: Vec<f32> = sa.iter().zip(sb.iter()).map(|(&a, &b)| op(a, b)).collect();
    let text = serde_json::to_string(&out).unwrap_or_else(|_| "[]".to_owned());
    let vec_out =
        turso_core::vector::operations::text::vector_from_text(VectorType::Float32Dense, &text)?;
    Ok(turso_core::vector::operations::serialize::vector_serialize(
        vec_out,
    )?)
}

pub(super) fn cypher_limit_int(args: &[Value]) -> Result<Value> {
    let Some(val) = args.first() else {
        return Ok(Value::Null);
    };
    match val {
        Value::Numeric(Numeric::Integer(i)) => {
            if *i < 0 {
                return Err(cypher_limbo_error(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!("NegativeIntegerArgument: SKIP/LIMIT cannot be negative ({i})"),
                ));
            }
            Ok(Value::from_i64(*i))
        }
        Value::Numeric(Numeric::Float(_)) => Err(cypher_limbo_error(
            crate::error::STATUS_SYNTAX_ERROR,
            "InvalidArgumentType: SKIP/LIMIT requires an integer, not a float",
        )),
        _ => Err(cypher_limbo_error(
            crate::error::STATUS_SYNTAX_ERROR,
            "InvalidArgumentType: SKIP/LIMIT requires a non-negative integer",
        )),
    }
}

pub(super) fn cypher_div(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Numeric(Numeric::Integer(a)), Value::Numeric(Numeric::Integer(b))) => {
            if *b == 0 {
                return Err(cypher_limbo_error(
                    STATUS_DIVISION_BY_ZERO,
                    "division by zero",
                ));
            }
            a.checked_div(*b)
                .map(Value::from_i64)
                .ok_or_else(|| cypher_limbo_error(STATUS_DATA_EXCEPTION, "integer overflow in /"))
        }
        (Value::Numeric(a), Value::Numeric(b)) => {
            // Cypher float division follows IEEE 754 (returns +/-Infinity or NaN on / 0.0).
            Ok(Value::from_f64(numeric_f64(*a) / numeric_f64(*b)))
        }
        (Value::Text(dur_raw), Value::Numeric(divisor)) => {
            let d = numeric_f64(*divisor);
            if d == 0.0 {
                return Err(cypher_limbo_error(
                    STATUS_DIVISION_BY_ZERO,
                    "division by zero",
                ));
            }
            if let Some(res) = super::temporal::try_duration_scale(dur_raw.as_str(), 1.0 / d) {
                return res;
            }
            Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "incompatible operand types for /",
            ))
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "incompatible operand types for /",
        )),
    }
}

pub(super) fn split(args: &[Value]) -> Result<Value> {
    let (Some(input), Some(delimiter)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(input, Value::Null) || matches!(delimiter, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(text) = input else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "split() requires string input",
        ));
    };
    let text = text.as_str();
    let parts: Vec<JsonValue> = match delimiter {
        Value::Text(delim) => {
            let delim_str = delim.as_str();
            if let Some(JsonValue::Array(delims)) = parse_json_container(delim_str) {
                let needles = delims
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        cypher_limbo_error(
                            STATUS_DATA_EXCEPTION,
                            "split() delimiter list must contain strings",
                        )
                    })?;
                split_multi(text, &needles)
                    .into_iter()
                    .map(JsonValue::String)
                    .collect()
            } else if delim_str.is_empty() {
                text.chars()
                    .map(|ch| JsonValue::String(ch.to_string()))
                    .collect()
            } else {
                text.split(delim_str)
                    .map(|part| JsonValue::String(part.to_owned()))
                    .collect()
            }
        }
        _ => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "split() requires string or string-list delimiter",
            ));
        }
    };
    Ok(render_json(&JsonValue::Array(parts)))
}

pub(super) fn cypher_range(args: &[Value]) -> Result<Value> {
    let (Some(start_v), Some(end_v)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(start_v, Value::Null) || matches!(end_v, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Numeric(Numeric::Integer(start)) = start_v else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "range() start must be an integer",
        ));
    };
    let Value::Numeric(Numeric::Integer(end)) = end_v else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "range() end must be an integer",
        ));
    };
    let step = match args.get(2) {
        None => 1i64,
        Some(Value::Null) => return Ok(Value::Null),
        Some(Value::Numeric(Numeric::Integer(s))) => *s,
        Some(_) => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "range() step must be an integer",
            ));
        }
    };
    if step == 0 {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "range() step must not be zero",
        ));
    }
    let mut out = Vec::new();
    let mut current = *start;
    const MAX_RANGE_ITEMS: usize = 1_000_000;
    while (step > 0 && current <= *end) || (step < 0 && current >= *end) {
        if out.len() >= MAX_RANGE_ITEMS {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "range() exceeded maximum list size",
            ));
        }
        out.push(JsonValue::from(current));
        match current.checked_add(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(render_json(&JsonValue::Array(out)))
}

pub(super) fn cypher_reverse(args: &[Value]) -> Result<Value> {
    let Some(val) = args.first() else {
        return Ok(Value::Null);
    };
    match val {
        Value::Null => Ok(Value::Null),
        Value::Text(text) => {
            if let Some(JsonValue::Array(mut items)) = parse_json_container(text.as_str()) {
                items.reverse();
                Ok(render_json(&JsonValue::Array(items)))
            } else {
                let reversed: String = text.as_str().chars().rev().collect();
                Ok(Value::build_text(reversed))
            }
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "reverse() requires a list or string",
        )),
    }
}

pub(super) fn cypher_to_boolean(args: &[Value]) -> Result<Value> {
    let Some(val) = args.first() else {
        return Ok(Value::Null);
    };
    match val {
        Value::Null => Ok(Value::Null),
        Value::Numeric(Numeric::Integer(0)) => Ok(Value::from_i64(0)),
        Value::Numeric(Numeric::Integer(1)) => Ok(Value::from_i64(1)),
        Value::Text(text) => match text.as_str().trim().to_ascii_lowercase().as_str() {
            "true" => Ok(Value::from_i64(1)),
            "false" => Ok(Value::from_i64(0)),
            _ => Ok(Value::Null),
        },
        _ => Ok(Value::Null),
    }
}

pub(super) fn cypher_prop_get(args: &[Value]) -> Result<Value> {
    let (Some(base), Some(Value::Text(prop))) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(base, Value::Null) {
        return Ok(Value::Null);
    }
    let prop_name = prop.as_str();
    if prop_name == "__turso_require_map__" {
        if let Value::Text(raw) = base {
            if let Some(JsonValue::Object(_)) = parse_json_container(raw.as_str()) {
                return Ok(Value::build_text(raw.as_str().to_owned()));
            }
        }
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: map projection requires a map, node, or relationship",
        ));
    }
    let Value::Text(raw) = base else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: property access requires a map, node, relationship, or temporal value",
        ));
    };
    let text = raw.as_str();
    if let Some(JsonValue::Object(map)) = parse_json_container(text) {
        return Ok(match map.get(prop_name) {
            None | Some(JsonValue::Null) => Value::Null,
            Some(JsonValue::Bool(b)) => Value::from_i64(i64::from(*b)),
            Some(JsonValue::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    Value::from_i64(i)
                } else {
                    Value::from_f64(n.as_f64().unwrap_or(0.0))
                }
            }
            Some(JsonValue::String(s)) => Value::build_text(s.clone()),
            Some(other) => Value::build_text(other.to_string()),
        });
    }
    if let Some(res) = super::temporal::try_temporal_or_duration_get(text, prop_name) {
        return res;
    }
    Err(cypher_limbo_error(
        STATUS_DATA_EXCEPTION,
        "InvalidArgumentType: property access requires a map, node, relationship, or temporal value",
    ))
}

fn numeric_f64(value: Numeric) -> f64 {
    match value {
        Numeric::Integer(v) => v as f64,
        Numeric::Float(v) => f64::from(v),
    }
}

fn format_scalar(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Numeric(Numeric::Integer(v)) => v.to_string(),
        Value::Numeric(Numeric::Float(v)) => f64::from(*v).to_string(),
        Value::Text(text) => text.as_str().to_owned(),
        Value::Blob(bytes) => format!("{bytes:?}"),
    }
}

pub(super) fn parse_json_container(text: &str) -> Option<JsonValue> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

pub(super) fn to_comparison_json(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Numeric(Numeric::Integer(v)) => JsonValue::from(*v),
        Value::Numeric(Numeric::Float(v)) => {
            serde_json::Number::from_f64(f64::from(*v)).map_or(JsonValue::Null, JsonValue::Number)
        }
        Value::Text(text) => parse_json_container(text.as_str())
            .unwrap_or_else(|| JsonValue::String(text.as_str().to_owned())),
        Value::Blob(bytes) => JsonValue::Array(bytes.iter().map(|b| JsonValue::from(*b)).collect()),
    }
}

pub(super) fn deep_equal(left: &JsonValue, right: &JsonValue) -> Option<bool> {
    match (left, right) {
        (JsonValue::Null, _) | (_, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) => Some(a == b),
        (JsonValue::Number(a), JsonValue::Number(b)) => {
            if let (Some(ia), Some(ib)) = (a.as_i64(), b.as_i64()) {
                Some(ia == ib)
            } else {
                Some(a.as_f64() == b.as_f64())
            }
        }
        (JsonValue::String(a), JsonValue::String(b)) => Some(a == b),
        (JsonValue::Array(la), JsonValue::Array(rb)) => {
            if la.len() != rb.len() {
                return Some(false);
            }
            let mut indeterminate = false;
            for (a, b) in la.iter().zip(rb.iter()) {
                match deep_equal(a, b) {
                    Some(false) => return Some(false),
                    None => indeterminate = true,
                    Some(true) => {}
                }
            }
            if indeterminate {
                None
            } else {
                Some(true)
            }
        }
        (JsonValue::Object(ma), JsonValue::Object(mb)) => {
            if ma.len() != mb.len() {
                return Some(false);
            }
            let mut indeterminate = false;
            for (key, va) in ma {
                let Some(vb) = mb.get(key) else {
                    return Some(false);
                };
                match deep_equal(va, vb) {
                    Some(false) => return Some(false),
                    None => indeterminate = true,
                    Some(true) => {}
                }
            }
            if indeterminate {
                None
            } else {
                Some(true)
            }
        }
        _ => Some(false),
    }
}

pub(super) fn cypher_json_op(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(op)), Some(left), Some(right)) = (args.first(), args.get(1), args.get(2))
    else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    let lhs = to_comparison_json(left);
    match op.as_str() {
        "->" => Ok(json_step(&lhs, &to_comparison_json(right))
            .map(json_value_to_turso)
            .unwrap_or(Value::Null)),
        "->>" => Ok(json_step(&lhs, &to_comparison_json(right))
            .map(json_value_to_text)
            .unwrap_or(Value::Null)),
        "#>" | "#>>" => {
            let rhs = to_comparison_json(right);
            let JsonValue::Array(steps) = rhs else {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "path operator requires a list right-hand operand",
                ));
            };
            let mut cur = &lhs;
            for step in &steps {
                let Some(next) = json_step(cur, step) else {
                    return Ok(Value::Null);
                };
                cur = next;
            }
            if op.as_str() == "#>>" {
                Ok(json_value_to_text(cur))
            } else {
                Ok(json_value_to_turso(cur))
            }
        }
        "?" => {
            let key = match right {
                Value::Text(s) => {
                    // Reject JSON arrays/objects as key for `?` (return false per AGE/PG).
                    if parse_json_container(s.as_str()).is_some() {
                        return Ok(Value::from_i64(0));
                    }
                    s.as_str()
                }
                _ => return Ok(Value::from_i64(0)),
            };
            let found = json_key_exists(&lhs, key);
            Ok(Value::from_i64(i64::from(found)))
        }
        "?|" | "?&" => {
            let rhs = to_comparison_json(right);
            let JsonValue::Array(items) = rhs else {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "key-existence list operator requires a list right-hand operand",
                ));
            };
            let found = if op.as_str() == "?|" {
                items
                    .iter()
                    .any(|item| item.as_str().is_some_and(|key| json_key_exists(&lhs, key)))
            } else {
                items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|key| json_key_exists(&lhs, key)))
            };
            Ok(Value::from_i64(i64::from(found)))
        }
        "@>" => {
            let rhs = to_comparison_json(right);
            Ok(Value::from_i64(i64::from(json_contains(&lhs, &rhs))))
        }
        "<@" => {
            let rhs = to_comparison_json(right);
            Ok(Value::from_i64(i64::from(json_contains(&rhs, &lhs))))
        }
        other => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unsupported json operator `{other}`"),
        )),
    }
}

pub(super) fn cypher_is_empty(args: &[Value]) -> Result<Value> {
    let Some(arg) = args.first() else {
        return Ok(Value::Null);
    };
    match arg {
        Value::Null => Ok(Value::Null),
        Value::Text(s) => {
            if let Some(container) = parse_json_container(s.as_str()) {
                let empty = match container {
                    JsonValue::Array(a) => a.is_empty(),
                    JsonValue::Object(m) => m.is_empty(),
                    _ => false,
                };
                Ok(Value::from_i64(i64::from(empty)))
            } else {
                Ok(Value::from_i64(i64::from(s.as_str().is_empty())))
            }
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: isEmpty() requires a list, map, or string",
        )),
    }
}

pub(super) fn cypher_cast_list(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(kind)), Some(list_val)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(list_val, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(text) = list_val else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("InvalidArgumentType: {}() requires a list", kind.as_str()),
        ));
    };
    let Some(JsonValue::Array(items)) = parse_json_container(text.as_str()) else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("InvalidArgumentType: {}() requires a list", kind.as_str()),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let converted = match kind.as_str() {
            "tointegerlist" => match &item {
                JsonValue::Number(n) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
                JsonValue::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64))
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
                JsonValue::Bool(b) => JsonValue::from(i64::from(*b)),
                _ => JsonValue::Null,
            },
            "tofloatlist" => match &item {
                JsonValue::Number(n) => n
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null),
                JsonValue::String(s) => s
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null),
                _ => JsonValue::Null,
            },
            "tostringlist" => match &item {
                JsonValue::Null => JsonValue::Null,
                JsonValue::String(s) => JsonValue::String(s.clone()),
                JsonValue::Bool(b) => JsonValue::String(b.to_string()),
                JsonValue::Number(n) => JsonValue::String(n.to_string()),
                _ => JsonValue::Null,
            },
            "tobooleanlist" => match &item {
                JsonValue::Bool(b) => JsonValue::Bool(*b),
                JsonValue::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" => JsonValue::Bool(true),
                    "false" => JsonValue::Bool(false),
                    _ => JsonValue::Null,
                },
                _ => JsonValue::Null,
            },
            _ => JsonValue::Null,
        };
        out.push(converted);
    }
    Ok(render_json(&JsonValue::Array(out)))
}

pub(super) fn cypher_index(args: &[Value]) -> Result<Value> {
    let (Some(base), Some(index)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(base, Value::Null) || matches!(index, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(raw) = base else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: cannot index non-list/non-map value",
        ));
    };
    let Some(container) = parse_json_container(raw.as_str()) else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: cannot index non-list/non-map value",
        ));
    };
    match container {
        JsonValue::Array(arr) => {
            let Value::Numeric(Numeric::Integer(raw_idx)) = index else {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "InvalidArgumentType: list index must be an integer",
                ));
            };
            let len = arr.len() as i64;
            let resolved = if *raw_idx < 0 {
                len + *raw_idx
            } else {
                *raw_idx
            };
            if resolved < 0 || resolved >= len {
                Ok(Value::Null)
            } else {
                Ok(json_value_to_turso(&arr[resolved as usize]))
            }
        }
        JsonValue::Object(map) => {
            let Value::Text(key) = index else {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "InvalidArgumentType: map index must be a string",
                ));
            };
            Ok(map
                .get(key.as_str())
                .map(json_value_to_turso)
                .unwrap_or(Value::Null))
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: cannot index scalar value",
        )),
    }
}

pub(super) fn cypher_cast(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(kind)), Some(val), Some(Value::Numeric(Numeric::Integer(strict)))) =
        (args.first(), args.get(1), args.get(2))
    else {
        return Ok(Value::Null);
    };
    if matches!(val, Value::Null) {
        return Ok(Value::Null);
    }
    let is_strict = *strict != 0;
    let reject = |msg: &str| -> Result<Value> {
        if is_strict {
            Err(cypher_limbo_error(STATUS_DATA_EXCEPTION, msg))
        } else {
            Ok(Value::Null)
        }
    };
    match kind.as_str() {
        "tointeger" => match val {
            Value::Numeric(Numeric::Integer(i)) => Ok(Value::from_i64(*i)),
            Value::Numeric(Numeric::Float(f)) => {
                let fv = f64::from(*f);
                if fv.is_nan() || fv.is_infinite() {
                    Ok(Value::Null)
                } else {
                    Ok(Value::from_i64(fv as i64))
                }
            }
            Value::Text(s) => {
                if parse_json_container(s.as_str()).is_some() {
                    return reject("InvalidArgumentType: toInteger() cannot convert list or map");
                }
                let t = s.as_str().trim();
                if let Ok(i) = t.parse::<i64>() {
                    Ok(Value::from_i64(i))
                } else if let Ok(f) = t.parse::<f64>() {
                    if f.is_finite() {
                        Ok(Value::from_i64(f as i64))
                    } else {
                        Ok(Value::Null)
                    }
                } else {
                    Ok(Value::Null)
                }
            }
            _ => reject("InvalidArgumentType: invalid argument to toInteger()"),
        },
        "tofloat" => match val {
            Value::Numeric(Numeric::Integer(i)) => Ok(Value::from_f64(*i as f64)),
            Value::Numeric(Numeric::Float(f)) => Ok(Value::from_f64(f64::from(*f))),
            Value::Text(s) => {
                if parse_json_container(s.as_str()).is_some() {
                    return reject("InvalidArgumentType: toFloat() cannot convert list or map");
                }
                match s.as_str().trim().parse::<f64>() {
                    Ok(f) => Ok(Value::from_f64(f)),
                    Err(_) => Ok(Value::Null),
                }
            }
            _ => reject("InvalidArgumentType: invalid argument to toFloat()"),
        },
        "tostring" => match val {
            Value::Numeric(Numeric::Integer(i)) => Ok(Value::build_text(i.to_string())),
            Value::Numeric(Numeric::Float(f)) => Ok(Value::build_text(f64::from(*f).to_string())),
            Value::Text(s) => {
                if parse_json_container(s.as_str()).is_some() {
                    return reject("InvalidArgumentType: toString() cannot convert list or map");
                }
                Ok(Value::build_text(s.as_str().to_owned()))
            }
            _ => reject("InvalidArgumentType: invalid argument to toString()"),
        },
        "toboolean" => match val {
            Value::Numeric(Numeric::Integer(0)) => Ok(Value::from_i64(0)),
            Value::Numeric(Numeric::Integer(1)) => Ok(Value::from_i64(1)),
            Value::Text(s) => {
                if parse_json_container(s.as_str()).is_some() {
                    return reject("InvalidArgumentValue: toBoolean() cannot convert list or map");
                }
                match s.as_str().trim().to_ascii_lowercase().as_str() {
                    "true" => Ok(Value::from_i64(1)),
                    "false" => Ok(Value::from_i64(0)),
                    _ => Ok(Value::Null),
                }
            }
            _ => reject("InvalidArgumentValue: invalid argument to toBoolean()"),
        },
        _ => Ok(Value::Null),
    }
}

pub(super) fn cypher_compare(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(op)), Some(left), Some(right)) = (args.first(), args.get(1), args.get(2))
    else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    let ord = match (left, right) {
        (Value::Numeric(Numeric::Integer(a)), Value::Numeric(Numeric::Integer(b))) => {
            Some(a.cmp(b))
        }
        (Value::Numeric(a), Value::Numeric(b)) => {
            let fa = numeric_f64(*a);
            let fb = numeric_f64(*b);
            if fa.is_nan() || fb.is_nan() {
                return Ok(Value::from_i64(0));
            }
            fa.partial_cmp(&fb)
        }
        (Value::Text(a), Value::Text(b)) => {
            if let Some(temporal_ord) = super::temporal::try_temporal_cmp(a.as_str(), b.as_str()) {
                temporal_ord
            } else {
                cypher_json_cmp(&to_comparison_json(left), &to_comparison_json(right))
            }
        }
        _ => cypher_json_cmp(&to_comparison_json(left), &to_comparison_json(right)),
    };
    let Some(ordering) = ord else {
        return Ok(Value::Null);
    };
    let matched = match op.as_str() {
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        ">=" => ordering.is_ge(),
        _ => return Ok(Value::Null),
    };
    Ok(Value::from_i64(i64::from(matched)))
}

pub(super) fn cypher_regex_match(args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    let (Value::Text(input), Value::Text(pattern)) = (left, right) else {
        return Ok(Value::Null);
    };
    let anchored = format!("^(?:{})$", pattern.as_str());
    let re = regex::Regex::new(&anchored).map_err(|err| {
        cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!(
                "InvalidRegex: invalid regular expression `{}`: {err}",
                pattern.as_str()
            ),
        )
    })?;
    Ok(Value::from_i64(i64::from(re.is_match(input.as_str()))))
}

fn cypher_json_cmp(a: &JsonValue, b: &JsonValue) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (JsonValue::Null, _) | (_, JsonValue::Null) => None,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => Some(x.cmp(y)),
        (JsonValue::Number(x), JsonValue::Number(y)) => {
            let fx = x.as_f64()?;
            let fy = y.as_f64()?;
            fx.partial_cmp(&fy)
        }
        (JsonValue::String(x), JsonValue::String(y)) => {
            if let Some(temporal_ord) = super::temporal::try_temporal_cmp(x, y) {
                temporal_ord
            } else {
                Some(x.cmp(y))
            }
        }
        (JsonValue::Array(la), JsonValue::Array(lb)) => {
            for (ea, eb) in la.iter().zip(lb.iter()) {
                match cypher_json_cmp(ea, eb) {
                    Some(std::cmp::Ordering::Equal) => {}
                    other => return other,
                }
            }
            Some(la.len().cmp(&lb.len()))
        }
        _ => None,
    }
}

fn json_step<'a>(cur: &'a JsonValue, step: &JsonValue) -> Option<&'a JsonValue> {
    match cur {
        JsonValue::Object(map) => step.as_str().and_then(|k| map.get(k)),
        JsonValue::Array(arr) => {
            let raw_idx = step
                .as_i64()
                .or_else(|| step.as_str().and_then(|s| s.parse::<i64>().ok()))?;
            let len = arr.len() as i64;
            let resolved = if raw_idx < 0 { len + raw_idx } else { raw_idx };
            if resolved < 0 || resolved >= len {
                None
            } else {
                arr.get(resolved as usize)
            }
        }
        _ => None,
    }
}

fn json_key_exists(lhs: &JsonValue, key: &str) -> bool {
    match lhs {
        JsonValue::Object(map) => map.contains_key(key),
        JsonValue::Array(arr) => arr.iter().any(|v| v.as_str() == Some(key)),
        _ => false,
    }
}

fn json_contains(lhs: &JsonValue, rhs: &JsonValue) -> bool {
    match (lhs, rhs) {
        (JsonValue::Object(la), JsonValue::Object(rb)) => rb
            .iter()
            .all(|(k, rv)| la.get(k).is_some_and(|lv| json_contains(lv, rv))),
        (JsonValue::Array(la), JsonValue::Array(rb)) => rb
            .iter()
            .all(|rv| la.iter().any(|lv| json_contains(lv, rv))),
        (JsonValue::Array(la), scalar) => la.iter().any(|lv| json_contains(lv, scalar)),
        (JsonValue::Number(a), JsonValue::Number(b)) => a.as_f64() == b.as_f64(),
        _ => lhs == rhs,
    }
}

pub(super) fn json_value_to_turso(v: &JsonValue) -> Value {
    match v {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(b) => Value::from_i64(i64::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from_i64(i)
            } else {
                Value::from_f64(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => Value::build_text(s.clone()),
        other => Value::build_text(other.to_string()),
    }
}

fn json_value_to_text(v: &JsonValue) -> Value {
    match v {
        JsonValue::Null => Value::Null,
        JsonValue::String(s) => Value::build_text(s.clone()),
        other => Value::build_text(other.to_string()),
    }
}

fn render_json(value: &JsonValue) -> Value {
    Value::build_text(value.to_string())
}

fn split_multi(text: &str, needles: &[String]) -> Vec<String> {
    if needles.is_empty() {
        return vec![text.to_owned()];
    }
    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor <= text.len() {
        let rest = &text[cursor..];
        let mut best: Option<(usize, usize)> = None;
        for needle in needles {
            if needle.is_empty() {
                continue;
            }
            if let Some(pos) = rest.find(needle.as_str()) {
                match best {
                    None => best = Some((pos, needle.len())),
                    Some((best_pos, best_len))
                        if pos < best_pos || (pos == best_pos && needle.len() > best_len) =>
                    {
                        best = Some((pos, needle.len()));
                    }
                    _ => {}
                }
            }
        }
        match best {
            Some((pos, len)) => {
                out.push(rest[..pos].to_owned());
                cursor += pos + len;
            }
            None => {
                out.push(rest.to_owned());
                break;
            }
        }
    }
    out
}

/// Encodes any Cypher runtime `Value` into a byte-sortable `Value::Blob`
/// implementing OpenCypher total ordering for `ORDER BY`:
/// `Map < List < Path < String < Boolean < Number < Temporal < NaN < NULL`.
pub(super) fn cypher_sort_key(args: &[Value]) -> Result<Value> {
    let mut out = Vec::with_capacity(16);
    match args.first() {
        None | Some(Value::Null) => out.push(0xFF),
        Some(v) => encode_core_sort_key(v, &mut out),
    }
    Ok(Value::Blob(out))
}

fn encode_core_sort_key(val: &Value, out: &mut Vec<u8>) {
    match val {
        Value::Null => out.push(0xFF),
        Value::Numeric(Numeric::Integer(i)) => encode_number_sort_key(*i as f64, Some(*i), out),
        Value::Numeric(Numeric::Float(f)) => encode_number_sort_key(f64::from(*f), None, out),
        Value::Text(t) => encode_text_or_json_sort_key(t.as_str(), out),
        Value::Blob(b) => {
            out.push(0x06);
            encode_escaped_bytes(b, out);
        }
    }
}

fn encode_text_or_json_sort_key(raw: &str, out: &mut Vec<u8>) {
    if let Some(json) = parse_json_container(raw) {
        encode_json_sort_key(&json, out);
        return;
    }
    if let Some(temporal_key) = super::temporal::try_temporal_sort_key(raw) {
        out.extend_from_slice(&temporal_key);
        return;
    }
    out.push(0x06);
    encode_escaped_bytes(raw.as_bytes(), out);
}

pub(super) fn encode_json_sort_key(json: &JsonValue, out: &mut Vec<u8>) {
    match json {
        JsonValue::Null => out.push(0xFF),
        JsonValue::Bool(b) => {
            out.push(0x07);
            out.push(u8::from(*b));
        }
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                encode_number_sort_key(i as f64, Some(i), out);
            } else {
                encode_number_sort_key(n.as_f64().unwrap_or(f64::NAN), None, out);
            }
        }
        JsonValue::String(s) => {
            if let Some(temporal_key) = super::temporal::try_temporal_sort_key(s) {
                out.extend_from_slice(&temporal_key);
            } else {
                out.push(0x06);
                encode_escaped_bytes(s.as_bytes(), out);
            }
        }
        JsonValue::Array(items) => {
            out.push(0x04);
            for item in items {
                out.push(0x01);
                encode_json_sort_key(item, out);
            }
            out.push(0x00);
        }
        JsonValue::Object(map) => {
            if map.get("nodes").is_some_and(JsonValue::is_array)
                && map.get("relationships").is_some_and(JsonValue::is_array)
                && map.len() == 2
            {
                out.push(0x05);
            } else {
                out.push(0x01);
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                out.push(0x01);
                encode_escaped_bytes(k.as_bytes(), out);
                encode_json_sort_key(&map[k], out);
            }
            out.push(0x00);
        }
    }
}

fn encode_number_sort_key(f: f64, exact_i64: Option<i64>, out: &mut Vec<u8>) {
    if f.is_nan() {
        out.push(0x0F);
        return;
    }
    out.push(0x08);
    // Normalize -0.0 to +0.0 so they sort identically.
    let norm = if f == 0.0 { 0.0 } else { f };
    let bits = norm.to_bits();
    let sortable = if (bits >> 63) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    };
    out.extend_from_slice(&sortable.to_be_bytes());
    let tie: u8 = match exact_i64 {
        Some(i) => {
            let roundtrip = norm as i64;
            if i < roundtrip {
                0
            } else if i > roundtrip {
                2
            } else {
                1
            }
        }
        None => 1,
    };
    out.push(tie);
}

fn encode_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0x01);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

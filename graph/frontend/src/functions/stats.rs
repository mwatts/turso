//! OpenCypher statistical aggregates, math, 3-valued `IN`, string predicates,
//! and special float constructors (`NaN` / `Inf`).

use serde_json::Value as JsonValue;
use turso_core::{Numeric, Result, Value};

use crate::error::{cypher_limbo_error, STATUS_DATA_EXCEPTION};

use super::cypher_ops::{
    deep_equal, encode_json_sort_key, json_value_to_turso, parse_json_container, to_comparison_json,
};

pub(super) fn cypher_percentile_cont(args: &[Value]) -> Result<Value> {
    let (Some(arr_val), Some(pct_val)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(arr_val, Value::Null) || matches!(pct_val, Value::Null) {
        return Ok(Value::Null);
    }
    let pct = parse_percentile(pct_val)?;
    let mut nums = extract_json_numbers(arr_val)?;
    if nums.is_empty() {
        return Ok(Value::Null);
    }
    nums.sort_by(|a, b| a.total_cmp(b));
    let n = nums.len();
    if n == 1 || pct == 0.0 {
        return Ok(Value::from_f64(nums[0]));
    }
    if pct == 1.0 {
        return Ok(Value::from_f64(nums[n - 1]));
    }
    let pos = pct * (n - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    let interpolated = nums[lo] + frac * (nums[hi] - nums[lo]);
    Ok(Value::from_f64(interpolated))
}

pub(super) fn cypher_percentile_disc(args: &[Value]) -> Result<Value> {
    let (Some(arr_val), Some(pct_val)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(arr_val, Value::Null) || matches!(pct_val, Value::Null) {
        return Ok(Value::Null);
    }
    let pct = parse_percentile(pct_val)?;
    let mut nums = extract_json_numbers(arr_val)?;
    if nums.is_empty() {
        return Ok(Value::Null);
    }
    nums.sort_by(|a, b| a.total_cmp(b));
    let idx = if pct == 0.0 {
        0
    } else {
        ((pct * nums.len() as f64).ceil() as usize)
            .saturating_sub(1)
            .min(nums.len() - 1)
    };
    Ok(Value::from_f64(nums[idx]))
}

pub(super) fn cypher_stdev(args: &[Value]) -> Result<Value> {
    let (Some(arr_val), Some(Value::Numeric(Numeric::Integer(is_sample)))) =
        (args.first(), args.get(1))
    else {
        return Ok(Value::from_f64(0.0));
    };
    if matches!(arr_val, Value::Null) {
        return Ok(Value::from_f64(0.0));
    }
    let nums = extract_json_numbers(arr_val)?;
    let n = nums.len();
    let sample = *is_sample != 0;
    if n == 0 || (sample && n <= 1) {
        return Ok(Value::from_f64(0.0));
    }
    let mean = nums.iter().sum::<f64>() / n as f64;
    let sum_sq: f64 = nums.iter().map(|x| (x - mean) * (x - mean)).sum();
    let denom = if sample { (n - 1) as f64 } else { n as f64 };
    Ok(Value::from_f64((sum_sq / denom).sqrt()))
}

pub(super) fn cypher_min_max(args: &[Value]) -> Result<Value> {
    let (Some(arr_val), Some(Value::Numeric(Numeric::Integer(is_max)))) =
        (args.first(), args.get(1))
    else {
        return Ok(Value::Null);
    };
    let Value::Text(raw) = arr_val else {
        return Ok(Value::Null);
    };
    let Some(JsonValue::Array(items)) = parse_json_container(raw.as_str()) else {
        return Ok(Value::Null);
    };
    let want_max = *is_max != 0;
    let mut best: Option<(Vec<u8>, JsonValue)> = None;
    for item in items {
        if item.is_null() {
            continue;
        }
        let mut key = Vec::with_capacity(16);
        encode_json_sort_key(&item, &mut key);
        let replace = match &best {
            None => true,
            Some((best_key, _)) => {
                if want_max {
                    key > *best_key
                } else {
                    key < *best_key
                }
            }
        };
        if replace {
            best = Some((key, item));
        }
    }
    Ok(best
        .map(|(_, v)| json_value_to_turso(&v))
        .unwrap_or(Value::Null))
}

pub(super) fn cypher_cot(args: &[Value]) -> Result<Value> {
    match args.first() {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Numeric(n)) => {
            let x = match n {
                Numeric::Integer(i) => *i as f64,
                Numeric::Float(f) => f64::from(*f),
            };
            Ok(Value::from_f64(1.0 / x.tan()))
        }
        _ => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: cot() requires a numeric argument",
        )),
    }
}

pub(super) fn cypher_str_pred(args: &[Value]) -> Result<Value> {
    let (Some(Value::Text(op)), Some(left), Some(right)) = (args.first(), args.get(1), args.get(2))
    else {
        return Ok(Value::Null);
    };
    let (Value::Text(lhs), Value::Text(rhs)) = (left, right) else {
        return Ok(Value::Null);
    };
    // JSON arrays/objects are non-string Cypher values stored as TEXT.
    if parse_json_container(lhs.as_str()).is_some() || parse_json_container(rhs.as_str()).is_some()
    {
        return Ok(Value::Null);
    }
    let matched = match op.as_str() {
        "starts_with" => lhs.as_str().starts_with(rhs.as_str()),
        "ends_with" => lhs.as_str().ends_with(rhs.as_str()),
        "contains" => lhs.as_str().contains(rhs.as_str()),
        _ => return Ok(Value::Null),
    };
    Ok(Value::from_i64(i64::from(matched)))
}

pub(super) fn cypher_in(args: &[Value]) -> Result<Value> {
    let (Some(elem), Some(list_val)) = (args.first(), args.get(1)) else {
        return Ok(Value::Null);
    };
    if matches!(list_val, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(raw) = list_val else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: IN right-hand operand must be a list",
        ));
    };
    let Some(JsonValue::Array(items)) = parse_json_container(raw.as_str()) else {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            "InvalidArgumentType: IN right-hand operand must be a list",
        ));
    };
    if items.is_empty() {
        return Ok(Value::from_i64(0));
    }
    if matches!(elem, Value::Null) {
        return Ok(Value::Null);
    }
    let target = to_comparison_json(elem);
    let mut saw_unknown = false;
    for item in &items {
        match deep_equal(&target, item) {
            Some(true) => return Ok(Value::from_i64(1)),
            Some(false) => {}
            None => saw_unknown = true,
        }
    }
    if saw_unknown {
        Ok(Value::Null)
    } else {
        Ok(Value::from_i64(0))
    }
}

pub(super) fn cypher_special_float(args: &[Value]) -> Result<Value> {
    match args.first() {
        Some(Value::Text(kind)) if kind.as_str() == "inf" => Ok(Value::from_f64(f64::INFINITY)),
        _ => Ok(Value::from_f64(f64::NAN)),
    }
}

fn parse_percentile(val: &Value) -> Result<f64> {
    let p = match val {
        Value::Numeric(Numeric::Integer(i)) => *i as f64,
        Value::Numeric(Numeric::Float(f)) => f64::from(*f),
        _ => {
            return Err(cypher_limbo_error(
                STATUS_DATA_EXCEPTION,
                "InvalidArgumentType: percentile must be a number between 0.0 and 1.0",
            ));
        }
    };
    if !(0.0..=1.0).contains(&p) || p.is_nan() {
        return Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("NumberOutOfRange: percentile {p} must be between 0.0 and 1.0"),
        ));
    }
    Ok(p)
}

fn extract_json_numbers(arr_val: &Value) -> Result<Vec<f64>> {
    let Value::Text(raw) = arr_val else {
        return Ok(Vec::new());
    };
    let Some(JsonValue::Array(items)) = parse_json_container(raw.as_str()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            JsonValue::Null => {}
            JsonValue::Number(n) => {
                if let Some(f) = n.as_f64() {
                    out.push(f);
                }
            }
            _ => {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    "InvalidArgumentType: numeric aggregation requires numeric values",
                ));
            }
        }
    }
    Ok(out)
}

/// Evaluates supplementary vector operations (`l1_distance`, `dims`, `norm`,
/// `l2_normalize`, `binary_quantize`) on JSON array strings or Turso native
/// `core/vector` blobs via `turso_core::vector::parse_vector`.
pub(super) fn cypher_vector_op(args: &[Value]) -> Result<Value> {
    let Some(Value::Text(op)) = args.first() else {
        return Ok(Value::Null);
    };
    let Some(a_val) = args.get(1) else {
        return Ok(Value::Null);
    };
    if matches!(a_val, Value::Null) {
        return Ok(Value::Null);
    }
    let vec_a = turso_core::vector::parse_vector(a_val, None)?;
    let a = vector_to_f64s(vec_a)?;
    match op.as_str() {
        "dims" => Ok(Value::from_i64(a.len() as i64)),
        "norm" => {
            let sq_sum: f64 = a.iter().map(|x| x * x).sum();
            Ok(Value::from_f64(sq_sum.sqrt()))
        }
        "l2_normalize" => {
            let norm: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
            let normalized: Vec<f32> = if norm == 0.0 {
                a.iter().map(|&x| x as f32).collect()
            } else {
                a.iter().map(|&x| (x / norm) as f32).collect()
            };
            let json = serde_json::to_string(&normalized).unwrap_or_else(|_| "[]".to_owned());
            Ok(Value::build_text(json))
        }
        "binary_quantize" => {
            let bits: String = a.iter().map(|&x| if x > 0.0 { '1' } else { '0' }).collect();
            Ok(Value::build_text(bits))
        }
        "l1_distance" => {
            let Some(b_val) = args.get(2) else {
                return Ok(Value::Null);
            };
            if matches!(b_val, Value::Null) {
                return Ok(Value::Null);
            }
            let vec_b = turso_core::vector::parse_vector(b_val, None)?;
            let b = vector_to_f64s(vec_b)?;
            if a.len() != b.len() {
                return Err(cypher_limbo_error(
                    STATUS_DATA_EXCEPTION,
                    format!("vector dimension mismatch: {} vs {}", a.len(), b.len()),
                ));
            }
            let dist: f64 = a.iter().zip(b.iter()).map(|(x, y)| (x - y).abs()).sum();
            Ok(Value::from_f64(dist))
        }
        other => Err(cypher_limbo_error(
            STATUS_DATA_EXCEPTION,
            format!("unsupported vector operation `{other}`"),
        )),
    }
}

fn vector_to_f64s(v: turso_core::vector::vector_types::Vector<'_>) -> Result<Vec<f64>> {
    use turso_core::vector::vector_types::VectorType;
    match v.vector_type {
        VectorType::Float32Dense => Ok(v.as_f32_slice().iter().map(|&x| f64::from(x)).collect()),
        VectorType::Float64Dense => Ok(v.as_f64_slice().to_vec()),
        _ => {
            let converted = turso_core::vector::operations::convert::vector_convert(
                v,
                VectorType::Float32Dense,
            )?;
            Ok(converted
                .as_f32_slice()
                .iter()
                .map(|&x| f64::from(x))
                .collect())
        }
    }
}

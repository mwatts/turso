//! Pure-Rust Cypher scalar function kernel with dual host bindings.
//!
//! `DialectHost` binds every function directly to `OpenOptions` via
//! `turso_core::native_ext::ScalarFunction` (zero FFI, zero `unsafe`).
//! `AttachHost` binds the same kernel to an already-open `Connection` via
//! `attach_ext::register_attach_functions`.

mod attach_ext;
mod cypher_ops;
mod native;
mod stats;
mod temporal;

pub(crate) use temporal::enter_statement_clock;

use turso_ast::FunctionId;
use turso_core::native_ext::FunctionArity;
use turso_core::{Result, Value};

pub(crate) use attach_ext::register_attach_functions;
pub(crate) use native::register_native_functions;

/// Stable dialect function metadata shared by `DialectHost` (`FunctionId` +
/// `GraphDialectTyping`) and `AttachHost`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CypherFuncSpec {
    pub(crate) id: FunctionId,
    pub(crate) name: &'static str,
    pub(crate) arity: FunctionArity,
    pub(crate) deterministic: bool,
    pub(crate) strict: bool,
    pub(crate) leakproof: bool,
}

pub(crate) const FUNC_DURATION_MAKE: FunctionId = FunctionId(1);
pub(crate) const FUNC_DURATION_PARSE: FunctionId = FunctionId(2);
pub(crate) const FUNC_DURATION_GET: FunctionId = FunctionId(3);
pub(crate) const FUNC_DURATION_ADD: FunctionId = FunctionId(4);
pub(crate) const FUNC_DURATION_NEG: FunctionId = FunctionId(5);
pub(crate) const FUNC_DURATION_BETWEEN: FunctionId = FunctionId(6);
pub(crate) const FUNC_TEMPORAL_MAKE: FunctionId = FunctionId(7);
pub(crate) const FUNC_TEMPORAL_TRUNCATE: FunctionId = FunctionId(8);
pub(crate) const FUNC_TEMPORAL_PARSE: FunctionId = FunctionId(9);
pub(crate) const FUNC_TEMPORAL_GET: FunctionId = FunctionId(10);
pub(crate) const FUNC_TEMPORAL_NOW: FunctionId = FunctionId(11);
pub(crate) const FUNC_DATETIME_ADD_DURATION: FunctionId = FunctionId(12);
pub(crate) const FUNC_DATETIME_SUB_DURATION: FunctionId = FunctionId(13);
pub(crate) const FUNC_CYPHER_RAISE: FunctionId = FunctionId(14);
pub(crate) const FUNC_CYPHER_EQUALS: FunctionId = FunctionId(15);
pub(crate) const FUNC_CYPHER_ADD: FunctionId = FunctionId(16);
pub(crate) const FUNC_CYPHER_SUB: FunctionId = FunctionId(17);
pub(crate) const FUNC_CYPHER_CONCAT: FunctionId = FunctionId(18);
pub(crate) const FUNC_CYPHER_DIV: FunctionId = FunctionId(19);
pub(crate) const FUNC_SPLIT: FunctionId = FunctionId(20);
pub(crate) const FUNC_CYPHER_RANGE: FunctionId = FunctionId(21);
pub(crate) const FUNC_CYPHER_REVERSE: FunctionId = FunctionId(22);
pub(crate) const FUNC_CYPHER_TO_BOOLEAN: FunctionId = FunctionId(23);
pub(crate) const FUNC_CYPHER_PROP_GET: FunctionId = FunctionId(24);
pub(crate) const FUNC_CYPHER_JSON_OP: FunctionId = FunctionId(25);
pub(crate) const FUNC_CYPHER_IS_EMPTY: FunctionId = FunctionId(26);
pub(crate) const FUNC_CYPHER_CAST_LIST: FunctionId = FunctionId(27);
pub(crate) const FUNC_CYPHER_INDEX: FunctionId = FunctionId(28);
pub(crate) const FUNC_CYPHER_CAST: FunctionId = FunctionId(29);
pub(crate) const FUNC_CYPHER_COMPARE: FunctionId = FunctionId(30);
pub(crate) const FUNC_CYPHER_REGEX_MATCH: FunctionId = FunctionId(31);
pub(crate) const FUNC_CYPHER_SORT_KEY: FunctionId = FunctionId(32);
pub(crate) const FUNC_CYPHER_PERCENTILE_CONT: FunctionId = FunctionId(33);
pub(crate) const FUNC_CYPHER_PERCENTILE_DISC: FunctionId = FunctionId(34);
pub(crate) const FUNC_CYPHER_STDEV: FunctionId = FunctionId(35);
pub(crate) const FUNC_CYPHER_MIN_MAX: FunctionId = FunctionId(36);
pub(crate) const FUNC_CYPHER_COT: FunctionId = FunctionId(37);
pub(crate) const FUNC_CYPHER_STR_PRED: FunctionId = FunctionId(38);
pub(crate) const FUNC_CYPHER_IN: FunctionId = FunctionId(39);
pub(crate) const FUNC_CYPHER_SPECIAL_FLOAT: FunctionId = FunctionId(40);
pub(crate) const FUNC_CYPHER_MUL: FunctionId = FunctionId(41);
pub(crate) const FUNC_CYPHER_LIMIT_INT: FunctionId = FunctionId(42);
pub(crate) const FUNC_CYPHER_VECTOR_OP: FunctionId = FunctionId(43);

pub(crate) const CYPHER_FUNCTIONS: [CypherFuncSpec; 43] = [
    CypherFuncSpec {
        id: FUNC_DURATION_MAKE,
        name: "duration_make",
        arity: FunctionArity::Variadic,
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DURATION_PARSE,
        name: "duration_parse",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DURATION_GET,
        name: "duration_get",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DURATION_ADD,
        name: "duration_add",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DURATION_NEG,
        name: "duration_neg",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DURATION_BETWEEN,
        name: "duration_between",
        arity: FunctionArity::OneOf(&[2, 3]),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_TEMPORAL_MAKE,
        name: "temporal_make",
        arity: FunctionArity::OneOf(&[2, 3]),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_TEMPORAL_TRUNCATE,
        name: "temporal_truncate",
        arity: FunctionArity::OneOf(&[2, 3, 4]),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_TEMPORAL_PARSE,
        name: "temporal_parse",
        arity: FunctionArity::OneOf(&[1, 2]),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_TEMPORAL_GET,
        name: "temporal_get",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_TEMPORAL_NOW,
        name: "temporal_now",
        arity: FunctionArity::OneOf(&[1, 2]),
        deterministic: false,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DATETIME_ADD_DURATION,
        name: "datetime_add_duration",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_DATETIME_SUB_DURATION,
        name: "datetime_sub_duration",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_RAISE,
        name: "cypher_raise",
        arity: FunctionArity::OneOf(&[1, 2]),
        deterministic: false,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_EQUALS,
        name: "cypher_equals",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: true,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_ADD,
        name: "cypher_add",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_SUB,
        name: "cypher_sub",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_CONCAT,
        name: "cypher_concat",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_DIV,
        name: "cypher_div",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_SPLIT,
        name: "split",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_RANGE,
        name: "cypher_range",
        arity: FunctionArity::OneOf(&[2, 3]),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_REVERSE,
        name: "cypher_reverse",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: true,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_TO_BOOLEAN,
        name: "cypher_to_boolean",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: true,
        leakproof: true,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_PROP_GET,
        name: "cypher_prop_get",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_JSON_OP,
        name: "cypher_json_op",
        arity: FunctionArity::Exact(3),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_IS_EMPTY,
        name: "cypher_is_empty",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_CAST_LIST,
        name: "cypher_cast_list",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_INDEX,
        name: "cypher_index",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_CAST,
        name: "cypher_cast",
        arity: FunctionArity::Exact(3),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_COMPARE,
        name: "cypher_compare",
        arity: FunctionArity::Exact(3),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_REGEX_MATCH,
        name: "cypher_regex_match",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_SORT_KEY,
        name: "cypher_sort_key",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_PERCENTILE_CONT,
        name: "cypher_percentile_cont",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_PERCENTILE_DISC,
        name: "cypher_percentile_disc",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_STDEV,
        name: "cypher_stdev",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_MIN_MAX,
        name: "cypher_min_max",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_COT,
        name: "cypher_cot",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_STR_PRED,
        name: "cypher_str_pred",
        arity: FunctionArity::Exact(3),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_IN,
        name: "cypher_in",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_SPECIAL_FLOAT,
        name: "cypher_special_float",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_MUL,
        name: "cypher_mul",
        arity: FunctionArity::Exact(2),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_LIMIT_INT,
        name: "cypher_limit_int",
        arity: FunctionArity::Exact(1),
        deterministic: true,
        strict: false,
        leakproof: false,
    },
    CypherFuncSpec {
        id: FUNC_CYPHER_VECTOR_OP,
        name: "cypher_vector_op",
        arity: FunctionArity::Variadic,
        deterministic: true,
        strict: false,
        leakproof: false,
    },
];

pub(crate) fn spec_by_id(id: FunctionId) -> Option<&'static CypherFuncSpec> {
    CYPHER_FUNCTIONS.iter().find(|spec| spec.id == id)
}

/// Evaluates a Cypher built-in function directly on `turso_core::Value`s.
pub(crate) fn eval_function(id: FunctionId, args: &[Value]) -> Result<Value> {
    match id {
        FUNC_DURATION_MAKE => temporal::duration_make(args),
        FUNC_DURATION_PARSE => temporal::duration_parse(args),
        FUNC_DURATION_GET => temporal::duration_get(args),
        FUNC_DURATION_ADD => temporal::duration_add(args),
        FUNC_DURATION_NEG => temporal::duration_neg(args),
        FUNC_DURATION_BETWEEN => temporal::duration_between(args),
        FUNC_TEMPORAL_MAKE => temporal::temporal_make(args),
        FUNC_TEMPORAL_TRUNCATE => temporal::temporal_truncate(args),
        FUNC_TEMPORAL_PARSE => temporal::temporal_parse(args),
        FUNC_TEMPORAL_GET => temporal::temporal_get(args),
        FUNC_TEMPORAL_NOW => temporal::temporal_now(args),
        FUNC_DATETIME_ADD_DURATION => temporal::datetime_add_duration(args),
        FUNC_DATETIME_SUB_DURATION => temporal::datetime_sub_duration(args),
        FUNC_CYPHER_RAISE => cypher_ops::cypher_raise(args),
        FUNC_CYPHER_EQUALS => cypher_ops::cypher_equals(args),
        FUNC_CYPHER_ADD => cypher_ops::cypher_add(args),
        FUNC_CYPHER_SUB => cypher_ops::cypher_sub(args),
        FUNC_CYPHER_CONCAT => cypher_ops::cypher_concat(args),
        FUNC_CYPHER_DIV => cypher_ops::cypher_div(args),
        FUNC_SPLIT => cypher_ops::split(args),
        FUNC_CYPHER_RANGE => cypher_ops::cypher_range(args),
        FUNC_CYPHER_REVERSE => cypher_ops::cypher_reverse(args),
        FUNC_CYPHER_TO_BOOLEAN => cypher_ops::cypher_to_boolean(args),
        FUNC_CYPHER_PROP_GET => cypher_ops::cypher_prop_get(args),
        FUNC_CYPHER_JSON_OP => cypher_ops::cypher_json_op(args),
        FUNC_CYPHER_IS_EMPTY => cypher_ops::cypher_is_empty(args),
        FUNC_CYPHER_CAST_LIST => cypher_ops::cypher_cast_list(args),
        FUNC_CYPHER_INDEX => cypher_ops::cypher_index(args),
        FUNC_CYPHER_CAST => cypher_ops::cypher_cast(args),
        FUNC_CYPHER_COMPARE => cypher_ops::cypher_compare(args),
        FUNC_CYPHER_REGEX_MATCH => cypher_ops::cypher_regex_match(args),
        FUNC_CYPHER_SORT_KEY => cypher_ops::cypher_sort_key(args),
        FUNC_CYPHER_PERCENTILE_CONT => stats::cypher_percentile_cont(args),
        FUNC_CYPHER_PERCENTILE_DISC => stats::cypher_percentile_disc(args),
        FUNC_CYPHER_STDEV => stats::cypher_stdev(args),
        FUNC_CYPHER_MIN_MAX => stats::cypher_min_max(args),
        FUNC_CYPHER_COT => stats::cypher_cot(args),
        FUNC_CYPHER_STR_PRED => stats::cypher_str_pred(args),
        FUNC_CYPHER_IN => stats::cypher_in(args),
        FUNC_CYPHER_SPECIAL_FLOAT => stats::cypher_special_float(args),
        FUNC_CYPHER_MUL => cypher_ops::cypher_mul(args),
        FUNC_CYPHER_LIMIT_INT => cypher_ops::cypher_limit_int(args),
        FUNC_CYPHER_VECTOR_OP => stats::cypher_vector_op(args),
        other => Err(crate::error::cypher_limbo_error(
            crate::error::STATUS_INTERNAL_ERROR,
            format!("unknown graph function id {}", other.0),
        )),
    }
}

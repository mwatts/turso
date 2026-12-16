//! Thin `Connection::register_static_extension` adapter for `AttachHost`.
//!
//! `AttachHost` attaches after `Database::open`, so `OpenOptions` has already
//! run. This adapter passes each function's `FunctionId` through `turso_ext`'s
//! `context: usize` slot into one dispatch routine calling the exact same
//! pure-Rust `eval_function` kernel used by `DialectHost`.

use std::ffi::CString;

use turso_ast::FunctionId;
use turso_core::{Connection, Value};
use turso_ext::{ContextDestructor, ExtensionApi, Value as ExtValue, ValueDestructor};

use super::{eval_function, CYPHER_FUNCTIONS};

/// Registers the Cypher function kernel dynamically on an already-open
/// `Connection` for `AttachHost`.
#[expect(
    unsafe_code,
    reason = "turso_ext ExtensionApi exposes raw C function pointers"
)]
pub(crate) fn register_attach_functions(connection: &Connection) {
    connection.register_static_extension(|api: &mut ExtensionApi| {
        for spec in CYPHER_FUNCTIONS {
            let cname = CString::new(spec.name).expect("static function name has no interior NUL");
            // SAFETY: `api.ctx` is valid during the callback, `cname` lives
            // across the call, and `spec.id.0 as usize` carries no allocation.
            unsafe {
                (api.register_scalar_function)(
                    api.ctx,
                    cname.as_ptr(),
                    -1,
                    spec.deterministic,
                    spec.id.0 as usize,
                    attach_dispatch,
                    None,
                    None,
                );
            }
        }
    });
}

#[expect(unsafe_code, reason = "turso_ext static scalar callback uses C ABI")]
unsafe extern "C" fn attach_dispatch(
    context: usize,
    argc: i32,
    argv: *const ExtValue,
    _context_destructor: Option<ContextDestructor>,
    _value_destructor: Option<ValueDestructor>,
) -> ExtValue {
    let slice = if argc <= 0 || argv.is_null() {
        &[]
    } else {
        // SAFETY: Turso passes `argc` initialized `ExtValue` elements.
        unsafe { std::slice::from_raw_parts(argv, argc as usize) }
    };
    let mut values = Vec::with_capacity(slice.len());
    for arg in slice {
        values.push(ext_to_value(arg));
    }
    match eval_function(FunctionId(context as u32), &values) {
        Ok(value) => value.to_ffi(),
        Err(err) => ExtValue::error_with_message(err.to_string()),
    }
}

fn ext_to_value(arg: &ExtValue) -> Value {
    match arg.value_type() {
        turso_ext::ValueType::Null => Value::Null,
        turso_ext::ValueType::Integer => Value::from_i64(arg.to_integer().unwrap_or(0)),
        turso_ext::ValueType::Float => Value::from_f64(arg.to_float().unwrap_or(0.0)),
        turso_ext::ValueType::Text => {
            Value::build_text(arg.to_text().unwrap_or_default().to_owned())
        }
        turso_ext::ValueType::Blob => Value::Blob(arg.to_blob().unwrap_or_default()),
        turso_ext::ValueType::Error => Value::Null,
    }
}

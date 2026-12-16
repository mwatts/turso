//! Pure-Rust `turso_core::native_ext` bindings for `DialectHost`.

use turso_ast::FunctionId;
use turso_core::dialect::ScalarFuncContext;
use turso_core::function::ExternalFunc;
use turso_core::native_ext::{ScalarCall, ScalarFunction};
use turso_core::types::IOResultOr;
use turso_core::{IOResult, OpenOptions, Register, Result, Value};

use super::{eval_function, CYPHER_FUNCTIONS};

/// Registers every Cypher built-in function on `OpenOptions` both by name and
/// by `FunctionId` (for `Expr::TypedCall`), with zero `unsafe` and zero FFI.
pub(crate) fn register_native_functions(mut options: OpenOptions) -> OpenOptions {
    for spec in CYPHER_FUNCTIONS {
        let func_by_name = ExternalFunc::new_native_scalar(
            spec.name.to_owned(),
            spec.arity,
            spec.deterministic,
            CypherScalarFunction(spec.id),
        )
        .expect("static Cypher function arity is valid");
        let func_by_id = ExternalFunc::new_native_scalar(
            spec.name.to_owned(),
            spec.arity,
            spec.deterministic,
            CypherScalarFunction(spec.id),
        )
        .expect("static Cypher function arity is valid");
        options = options
            .extension_function(func_by_name)
            .extension_function_by_id(spec.id, func_by_id);
    }
    options
}

#[derive(Debug, Clone, Copy)]
struct CypherScalarFunction(FunctionId);

impl ScalarFunction for CypherScalarFunction {
    type Call = CypherScalarCall;

    fn create_call(&self) -> Result<Self::Call> {
        Ok(CypherScalarCall(self.0))
    }
}

struct CypherScalarCall(FunctionId);

impl ScalarCall for CypherScalarCall {
    type Output = Value;

    fn step(
        &mut self,
        _context: &ScalarFuncContext<'_>,
        args: &[Register],
    ) -> IOResultOr<Self::Output> {
        let values = args
            .iter()
            .map(|reg| reg.get_value().clone())
            .collect::<Vec<_>>();
        Ok(IOResult::Done(eval_function(self.0, &values)?))
    }
}

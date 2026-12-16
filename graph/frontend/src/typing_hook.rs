//! Expression typing hook for `GraphDialect`, mirroring
//! `postgres/frontend/typing_hook.rs`.

use turso_ast::{DialectType, Expr, FunctionId, TypingContext};
use turso_core::dialect::{CastContext, DialectTyping, FunctionInfo, Untyped, Volatility};
use turso_core::Result;

use crate::error::{cypher_limbo_error, STATUS_FEATURE_NOT_SUPPORTED};
use crate::functions;

/// How `GraphDialectTyping` treats expressions without an explicit graph type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TypingMode {
    /// Delegates untyped SQL expressions to the core SQLite rules.
    #[default]
    Fallback,
    /// Refuses untyped expressions with status `0A000` (used in typing audits).
    Strict,
}

#[derive(Debug, Default)]
pub(crate) struct GraphDialectTyping {
    mode: TypingMode,
}

impl GraphDialectTyping {
    pub(crate) fn new(mode: TypingMode) -> Self {
        Self { mode }
    }
}

impl DialectTyping for GraphDialectTyping {
    fn type_expr(&self, _expr: &mut Expr, _context: &dyn TypingContext) -> Result<()> {
        Ok(())
    }

    fn function(&self, function: FunctionId) -> FunctionInfo {
        match functions::spec_by_id(function) {
            Some(spec) => FunctionInfo {
                strict: spec.strict,
                volatility: if spec.deterministic {
                    Volatility::Immutable
                } else {
                    Volatility::Volatile
                },
                leakproof: spec.leakproof,
            },
            None => FunctionInfo {
                strict: false,
                volatility: Volatility::Volatile,
                leakproof: false,
            },
        }
    }

    fn untyped(&self, part: Untyped) -> Result<()> {
        match self.mode {
            TypingMode::Fallback => Ok(()),
            TypingMode::Strict => Err(cypher_limbo_error(
                STATUS_FEATURE_NOT_SUPPORTED,
                format!("untyped graph expression part: {part:?}"),
            )),
        }
    }

    fn declared_type(&self, _name: &str) -> Option<DialectType> {
        None
    }

    fn common_type(&self, _inputs: &[DialectType]) -> Option<DialectType> {
        None
    }

    fn coerce(
        &self,
        _expr: &Expr,
        _from: DialectType,
        _to: DialectType,
        _context: CastContext,
        _engine: &dyn TypingContext,
    ) -> Option<Expr> {
        None
    }
}

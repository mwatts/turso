//! `GraphDialect` and `GraphDialectChecks`.
//!
//! `GraphDialect` delegates shared SQLite semantics to
//! `turso_sqlite::SqliteDialect` via `#[turso_macros::delegate]` and explicitly
//! overrides every graph-specific hook (zero defaults on `Dialect`,
//! `DialectChecks`, and `DialectTyping`).

use turso_ast as ast;
use turso_core::dialect::{CastSource, Catalog, Dialect, DialectChecks, DialectTyping, TypeRef};
use turso_core::schema::{BTreeTable, ForeignKey, ForeignKeyTargetProblem, Schema, TypeDef};
use turso_core::{LimboError, OpenOptions, Result};

use crate::catalog::GraphCatalog;
use crate::functions::register_native_functions;
use crate::typing_hook::{GraphDialectTyping, TypingMode};
use crate::vtab::register_native_vtabs;

/// Dialect name registered with `turso_core::Database`.
pub const GRAPH_DIALECT_NAME: &str = "graph-cypher";

/// The Cypher graph dialect.
#[derive(Debug, Default)]
pub struct GraphDialect {
    catalog: GraphCatalog,
    checks: GraphDialectChecks,
    typing: GraphDialectTyping,
}

impl GraphDialect {
    pub fn with_typing(mode: TypingMode) -> Self {
        Self {
            catalog: GraphCatalog,
            checks: GraphDialectChecks,
            typing: GraphDialectTyping::new(mode),
        }
    }
}

#[turso_macros::delegate(to = turso_sqlite::SqliteDialect)]
impl Dialect for GraphDialect {
    fn name(&self) -> &'static str {
        GRAPH_DIALECT_NAME
    }

    fn format_error(&self, error: LimboError) -> LimboError {
        match error {
            LimboError::Dialect(_) => error,
            other => other,
        }
    }

    fn register_native_extensions(&self, options: OpenOptions) -> OpenOptions {
        let options = register_native_functions(options);
        register_native_vtabs(options)
    }

    fn catalog(&self) -> &dyn Catalog {
        &self.catalog
    }

    fn checks(&self) -> &dyn DialectChecks {
        &self.checks
    }

    fn typing(&self) -> &dyn DialectTyping {
        &self.typing
    }

    fn nan_is_a_value(&self) -> bool {
        true
    }
}

#[derive(Debug, Default)]
struct GraphDialectChecks;

impl DialectChecks for GraphDialectChecks {
    fn validate_attach(&self) -> Result<()> {
        Ok(())
    }

    fn check_capture_data_changes(&self) -> Result<()> {
        Ok(())
    }

    fn check_column_type(
        &self,
        _column: &str,
        _type_def: &TypeDef,
        _array_dimensions: u32,
    ) -> Result<()> {
        Ok(())
    }

    fn check_domain_base_type(&self, _type_def: &TypeDef) -> Result<()> {
        Ok(())
    }

    fn check_ctas_column_type(&self, _column: &str, _type_name: Option<&str>) -> Result<()> {
        Ok(())
    }

    fn check_string_literal_comparison(&self, _type_name: &str) -> Result<()> {
        Ok(())
    }

    fn check_column_default(
        &self,
        _column_name: &str,
        _source: &dyn Fn() -> CastSource,
        _column_type: &TypeRef,
    ) -> Result<()> {
        Ok(())
    }

    fn check_foreign_key_target<'a>(
        &self,
        _problem: &dyn Fn() -> Option<ForeignKeyTargetProblem<'a>>,
    ) -> Result<()> {
        Ok(())
    }

    fn check_foreign_key_column_types(
        &self,
        _schema: &Schema,
        _fk: &ForeignKey,
        _child: &BTreeTable,
        _parent: &BTreeTable,
    ) -> Result<()> {
        Ok(())
    }

    fn check_condition_type(
        &self,
        _construct: &str,
        _condition: &ast::Expr,
        _source: &dyn Fn() -> CastSource,
        _domain: &dyn Fn() -> Option<String>,
        _condition_type: &TypeRef,
    ) -> Result<()> {
        Ok(())
    }

    fn check_index_key_type(&self, _column_type: &TypeRef, _base_type: &TypeRef) -> Result<()> {
        Ok(())
    }
}

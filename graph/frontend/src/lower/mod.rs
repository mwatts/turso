//! Direct Cypher -> `turso_ast` compiler (zero SQL string formatting or
//! re-parsing).

pub(crate) mod ast_builder;
pub(crate) mod expr;
pub(crate) mod mutation;
pub(crate) mod read;

use std::sync::Arc;

use turso_ast as ast;
use turso_graph_cypher::{Clause, Query};

use crate::error::Result;
use crate::schema_state::RegisteredGraph;

/// Pure-data cell value stored in a session-registered Cypher procedure table
/// (decoupled from `turso_core::Value` so the read compiler stays core-free).
#[derive(Debug, Clone, PartialEq)]
pub enum ProcedureValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

/// Definition of a session-registered Cypher procedure callable via
/// `CALL name(args...) YIELD ...`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcedureSpec {
    pub name: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    /// Rows with `inputs.len() + outputs.len()` columns: input values first,
    /// followed by output values.
    pub rows: Vec<Vec<ProcedureValue>>,
}

/// Compilation options controlled by the active host mode.
#[derive(Debug, Clone)]
pub(crate) struct LowerOptions {
    /// When true (`DialectHost`), Cypher built-ins run via pure-Rust
    /// `native_ext`; when false (`AttachHost`), via dynamically registered
    /// static extension functions.
    pub(crate) use_typed_calls: bool,
    /// Session-registered procedures visible to `CALL proc(...) YIELD ...`.
    pub(crate) procedures: Arc<[ProcedureSpec]>,
}

/// Output of compiling a read-only Cypher query into `turso_ast::Select`,
/// including the 1-based positional order of referenced `$param` names and
/// inferred column value types.
pub(crate) struct CompiledQuery {
    pub(crate) select: ast::Select,
    pub(crate) param_order: Vec<String>,
    pub(crate) result_types: Vec<turso_graph_ir::ValueType>,
}

/// Returns true when any clause in `query` mutates graph state.
pub(crate) fn is_mutation_query(query: &Query) -> bool {
    let branch_mutates = |clauses: &[turso_graph_cypher::Spanned<Clause>]| {
        clauses.iter().any(|c| {
            matches!(
                c.value,
                Clause::Create(_)
                    | Clause::Merge(_)
                    | Clause::Set(_)
                    | Clause::Remove(_)
                    | Clause::Delete(_)
                    | Clause::Foreach(_)
            )
        })
    };
    branch_mutates(&query.clauses) || query.unions.iter().any(|u| branch_mutates(&u.clauses))
}

/// Compiles a read-only Cypher `Query` directly into a `turso_ast::Select`
/// together with its `$param` binding order.
pub(crate) fn compile_read_query(
    graph: &RegisteredGraph,
    query: &Query,
    options: LowerOptions,
) -> Result<CompiledQuery> {
    read::lower_query(graph, query, options)
}

/// Compiles a read-only Cypher `Query` into `EXPLAIN QUERY PLAN` (`Text` or
/// `Json`).
pub(crate) fn compile_explain_query(
    graph: &RegisteredGraph,
    query: &Query,
    options: LowerOptions,
    json: bool,
) -> Result<(ast::Cmd, Vec<String>)> {
    let compiled = read::lower_query(graph, query, options)?;
    let format = if json {
        ast::EqpFormat::Json
    } else {
        ast::EqpFormat::Text
    };
    Ok((
        ast::Cmd::ExplainQueryPlan {
            stmt: ast::Stmt::Select(compiled.select),
            format,
        },
        compiled.param_order,
    ))
}

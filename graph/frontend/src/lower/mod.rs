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

/// Returns true when `query` uses `shortestPath`, `allShortestPaths`,
/// `shortest_path`, or `all_shortest_paths` and therefore needs a fresh CSR
/// snapshot for `graph_expand`.
pub(crate) fn uses_shortest_path(query: &Query) -> bool {
    fn expr_uses(expr: &turso_graph_cypher::Expression) -> bool {
        use turso_graph_cypher::Expression as E;
        match expr {
            E::Function {
                name, arguments, ..
            } => {
                let lc = name.value.to_ascii_lowercase();
                matches!(
                    lc.as_str(),
                    "shortestpath" | "allshortestpaths" | "shortest_path" | "all_shortest_paths"
                ) || arguments.iter().any(|a| expr_uses(&a.value))
            }
            E::Binary { left, right, .. } => expr_uses(&left.value) || expr_uses(&right.value),
            E::Unary { operand, .. } | E::HasLabels { operand, .. } | E::Cast { operand, .. } => {
                expr_uses(&operand.value)
            }
            E::Property { entity, .. } => expr_uses(&entity.value),
            E::Index { base, index } => expr_uses(&base.value) || expr_uses(&index.value),
            E::Slice { base, from, to } => {
                expr_uses(&base.value)
                    || from.as_deref().is_some_and(|e| expr_uses(&e.value))
                    || to.as_deref().is_some_and(|e| expr_uses(&e.value))
            }
            E::List(items) => items.iter().any(|e| expr_uses(&e.value)),
            E::Map(entries) => entries.iter().any(|(_, v)| expr_uses(&v.value)),
            E::MapProjection { items, .. } => items.iter().any(|i| match i {
                turso_graph_cypher::MapProjectionItem::Literal { value, .. } => {
                    expr_uses(&value.value)
                }
                _ => false,
            }),
            E::ListComprehension {
                list,
                predicate,
                map,
                ..
            } => {
                expr_uses(&list.value)
                    || predicate.as_deref().is_some_and(|e| expr_uses(&e.value))
                    || map.as_deref().is_some_and(|e| expr_uses(&e.value))
            }
            E::PatternComprehension {
                path,
                predicate,
                projection,
            } => {
                path.shortest_path.is_some()
                    || predicate.as_deref().is_some_and(|e| expr_uses(&e.value))
                    || expr_uses(&projection.value)
            }
            E::Case {
                subject,
                branches,
                default,
            } => {
                subject.as_deref().is_some_and(|e| expr_uses(&e.value))
                    || branches
                        .iter()
                        .any(|(c, t)| expr_uses(&c.value) || expr_uses(&t.value))
                    || default.as_deref().is_some_and(|e| expr_uses(&e.value))
            }
            E::Quantifier {
                list, predicate, ..
            } => expr_uses(&list.value) || expr_uses(&predicate.value),
            E::Reduce {
                initial,
                list,
                expression,
                ..
            } => expr_uses(&initial.value) || expr_uses(&list.value) || expr_uses(&expression.value),
            E::PatternSubquery {
                paths, predicate, ..
            } => {
                paths.elements.iter().any(|el| {
                    matches!(el, turso_graph_cypher::PatternElement::Path(p) if p.shortest_path.is_some())
                }) || predicate.as_deref().is_some_and(|e| expr_uses(&e.value))
            }
            E::QuerySubquery { query, .. } => uses_shortest_path(query),
            _ => false,
        }
    }

    fn branch_uses(clauses: &[turso_graph_cypher::Spanned<Clause>]) -> bool {
        clauses.iter().any(|c| match &c.value {
            Clause::Match(m) => {
                m.paths.elements.iter().any(|el| {
                    matches!(el, turso_graph_cypher::PatternElement::Path(p) if p.shortest_path.is_some())
                }) || m.predicate.as_ref().is_some_and(|p| expr_uses(&p.value))
            }
            Clause::Return(proj) | Clause::With(proj) => {
                proj.items.iter().any(|i| {
                    matches!(
                        i,
                        turso_graph_cypher::ProjectionItem::Expression { expression, .. }
                            if expr_uses(&expression.value)
                    )
                }) || proj.predicate.as_ref().is_some_and(|p| expr_uses(&p.value))
            }
            Clause::Unwind(u) => expr_uses(&u.expression.value),
            Clause::CallSubquery(sub) => uses_shortest_path(sub),
            _ => false,
        })
    }

    branch_uses(&query.clauses) || query.unions.iter().any(|u| branch_uses(&u.clauses))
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

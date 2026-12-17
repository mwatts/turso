//! Cypher mutation executor (`CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`,
//! `DETACH DELETE`, `FOREACH`, `UNWIND`, `WITH`, and n-ary `RolePattern`) over
//! minimal owned storage (`__turso_internal_g_{n,l,e,r}{id}`) and
//! `__turso_internal_g_seq`.
//!
//! Runs atomically inside `with_write_tx`, uses native JSONB (`jsonb`,
//! `jsonb_set`, `jsonb_remove`, `jsonb_patch`) for properties and labels, binds
//! `$param` parameters, and evaluates any trailing `RETURN` clause via compiled
//! `turso_ast` `SELECT` in VDBE.

mod create_merge;
mod return_eval;
mod set_delete;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use turso_core::{Connection, Value};
use turso_graph_cypher::{
    Clause, Expression, ForeachClause, PathPattern, PatternElement, ProjectionClause, Query,
};

use crate::catalog::with_write_tx;
use crate::error::{Error, Result};
use crate::lower::LowerOptions;
use crate::params::Parameters;
use crate::schema_state::RegisteredGraph;

use create_merge::{exec_create, exec_merge};
pub(crate) use return_eval::bind_query_params;
use return_eval::{eval_list_expr, eval_mutation_return, eval_mutation_with, match_binding_rows};
use set_delete::{exec_delete, exec_remove, exec_set, validate_delete_expr};

#[derive(Debug, Clone)]
pub(super) enum BoundValue {
    Node(i64),
    Edge(i64),
    Scalar(Value),
}

/// Executes a mutating Cypher `Query` atomically and returns rows and inferred
/// column value types from any trailing `RETURN` clause.
pub(crate) fn execute_mutation(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    query: &Query,
    params: &Parameters,
    options: LowerOptions,
) -> Result<(Vec<Vec<Value>>, Vec<turso_graph_ir::ValueType>)> {
    if !graph.owned {
        return Err(Error::not_supported(
            "Cypher mutations currently require an owned graph (`create_owned_graph`)",
        ));
    }
    let graph_id = graph.id.get() as i64;
    with_write_tx(conn, || {
        let mut rows: Vec<HashMap<String, BoundValue>> = vec![HashMap::new()];
        let mut known_vars: HashSet<String> = HashSet::new();
        let mut return_clause: Option<&ProjectionClause> = None;

        for spanned in &query.clauses {
            match &spanned.value {
                Clause::Return(ret) => {
                    return_clause = Some(ret);
                }
                _ => {
                    exec_clause(
                        conn,
                        graph,
                        graph_id,
                        &spanned.value,
                        &mut rows,
                        &mut known_vars,
                        params,
                        options.clone(),
                    )?;
                }
            }
        }

        crate::constraints::enforce_owned_constraints(conn, graph)?;
        crate::fts::sync_owned_fts_indexes(conn, graph)?;

        match return_clause {
            Some(ret) => eval_mutation_return(conn, graph, graph_id, ret, &rows, params, options),
            None => Ok((Vec::new(), Vec::new())),
        }
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal mutation pipeline clause dispatcher"
)]
fn exec_clause(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &Clause,
    rows: &mut Vec<HashMap<String, BoundValue>>,
    known_vars: &mut HashSet<String>,
    params: &Parameters,
    options: LowerOptions,
) -> Result<()> {
    match clause {
        Clause::Match(m) => {
            collect_pattern_var_names(&m.paths.elements, known_vars);
            *rows = match_binding_rows(conn, graph, m, rows, params, options)?;
        }
        Clause::Unwind(u) => {
            known_vars.insert(u.alias.value.clone());
            let mut next_rows = Vec::new();
            for binding in rows.iter() {
                let items =
                    eval_list_expr(conn, graph, graph_id, &u.expression.value, binding, params)?;
                for item in items {
                    let mut cloned = binding.clone();
                    cloned.insert(u.alias.value.clone(), BoundValue::Scalar(item));
                    next_rows.push(cloned);
                }
            }
            *rows = next_rows;
        }
        Clause::With(with_proj) => {
            *rows = eval_mutation_with(conn, graph, graph_id, with_proj, rows, params, options)?;
            let mut next_known = HashSet::new();
            for (idx, item) in with_proj.items.iter().enumerate() {
                match item {
                    turso_graph_cypher::ProjectionItem::All(_) => {
                        next_known.extend(known_vars.iter().cloned());
                    }
                    turso_graph_cypher::ProjectionItem::Expression { expression, alias } => {
                        let key = alias.as_ref().map(|a| a.value.clone()).unwrap_or_else(|| {
                            match &expression.value {
                                Expression::Variable(v) => v.clone(),
                                _ => format!("c{idx}"),
                            }
                        });
                        next_known.insert(key);
                    }
                }
            }
            *known_vars = next_known;
        }
        Clause::Create(c) => {
            collect_pattern_var_names(&c.paths.elements, known_vars);
            for binding in rows.iter_mut() {
                exec_create(conn, graph, graph_id, c, binding, params)?;
            }
        }
        Clause::Merge(m) => {
            collect_pattern_var_names(std::slice::from_ref(&m.path), known_vars);
            for binding in rows.iter_mut() {
                exec_merge(conn, graph, graph_id, m, binding, params, options.clone())?;
            }
        }
        Clause::Set(s) => {
            for binding in rows.iter() {
                exec_set(conn, graph, graph_id, s, binding, params)?;
            }
        }
        Clause::Remove(r) => {
            for binding in rows.iter() {
                exec_remove(conn, graph, graph_id, r, binding, params)?;
            }
        }
        Clause::Delete(d) => {
            for expr in &d.expressions {
                validate_delete_expr(&expr.value, known_vars)?;
            }
            for binding in rows.iter() {
                exec_delete(conn, graph, graph_id, d, binding, params)?;
            }
        }
        Clause::Call(call) => {
            let span = call.name.span;
            let mut next_rows = Vec::new();
            let yield_names: Vec<String> = if call.yields.is_empty() {
                let short = call
                    .name
                    .value
                    .rsplit('.')
                    .next()
                    .unwrap_or(&call.name.value);
                vec![short.to_owned()]
            } else {
                call.yields
                    .iter()
                    .map(|y| {
                        y.alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .unwrap_or_else(|| y.name.value.clone())
                    })
                    .collect()
            };
            for yn in &yield_names {
                known_vars.insert(yn.clone());
            }
            let ret_items = yield_names
                .iter()
                .map(|yn| turso_graph_cypher::ProjectionItem::Expression {
                    expression: turso_graph_cypher::Spanned::new(
                        Expression::Variable(yn.clone()),
                        span,
                    ),
                    alias: Some(turso_graph_cypher::Spanned::new(yn.clone(), span)),
                })
                .collect();
            let call_with_yield = if call.yields.is_empty() && !call.yield_all {
                let mut cloned = call.clone();
                cloned.yield_all = true;
                cloned
            } else {
                call.clone()
            };
            let synth = Query {
                clauses: vec![
                    turso_graph_cypher::Spanned::new(Clause::Call(call_with_yield), span),
                    turso_graph_cypher::Spanned::new(
                        Clause::Return(ProjectionClause {
                            distinct: false,
                            items: ret_items,
                            predicate: None,
                            order_by: Vec::new(),
                            skip: None,
                            limit: None,
                        }),
                        span,
                    ),
                ],
                unions: Vec::new(),
                span,
            };
            let compiled = crate::lower::read::lower_query(graph, &synth, options)?;
            let mut stmt = conn.prepare_ast_stmt(turso_ast::Stmt::Select(compiled.select))?;
            bind_query_params(&mut stmt, &compiled.param_order, params)?;
            let call_rows = stmt.run_collect_rows()?;
            for binding in rows.iter() {
                for crow in &call_rows {
                    let mut merged = binding.clone();
                    for (yn, val) in yield_names.iter().zip(crow.iter()) {
                        merged.insert(yn.clone(), BoundValue::Scalar(val.clone()));
                    }
                    next_rows.push(merged);
                }
            }
            *rows = next_rows;
        }
        Clause::Foreach(fe) => {
            for binding in rows.iter() {
                exec_foreach(
                    conn,
                    graph,
                    graph_id,
                    fe,
                    binding,
                    known_vars,
                    params,
                    options.clone(),
                )?;
            }
        }
        other => {
            return Err(Error::not_supported(format!(
                "clause `{other:?}` not yet supported inside mutation pipeline"
            )));
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal FOREACH mutation clause executor"
)]
fn exec_foreach(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &ForeachClause,
    outer_binding: &HashMap<String, BoundValue>,
    outer_known: &HashSet<String>,
    params: &Parameters,
    options: LowerOptions,
) -> Result<()> {
    let items = eval_list_expr(
        conn,
        graph,
        graph_id,
        &clause.list.value,
        outer_binding,
        params,
    )?;
    for item in items {
        let mut inner_rows = vec![outer_binding.clone()];
        inner_rows[0].insert(clause.variable.value.clone(), BoundValue::Scalar(item));
        let mut inner_known = outer_known.clone();
        inner_known.insert(clause.variable.value.clone());
        for body_clause in &clause.body {
            exec_clause(
                conn,
                graph,
                graph_id,
                &body_clause.value,
                &mut inner_rows,
                &mut inner_known,
                params,
                options.clone(),
            )?;
        }
    }
    Ok(())
}

fn collect_pattern_var_names(elements: &[PatternElement], out: &mut HashSet<String>) {
    for elem in elements {
        match elem {
            PatternElement::Path(path) => collect_path_var_names(path, out),
            PatternElement::Roles(roles) => {
                if let Some(var) = &roles.variable {
                    out.insert(var.value.clone());
                }
            }
        }
    }
}

fn collect_path_var_names(path: &PathPattern, out: &mut HashSet<String>) {
    if let Some(var) = &path.variable {
        out.insert(var.value.clone());
    }
    if let Some(var) = &path.start.variable {
        out.insert(var.value.clone());
    }
    for (rel, node) in &path.steps {
        if let Some(var) = &rel.variable {
            out.insert(var.value.clone());
        }
        if let Some(var) = &node.variable {
            out.insert(var.value.clone());
        }
    }
}

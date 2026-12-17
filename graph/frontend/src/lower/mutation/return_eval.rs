//! Mutation pipeline `MATCH`, `WITH`, `RETURN`, and scalar/list expression evaluation.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::{Map as JsonMap, Value as JsonValue};
use turso_ast as ast;
use turso_core::{Connection, Numeric, Value};
use turso_graph_cypher::{
    Clause, Expression, Literal, MatchClause, PathPattern, PatternElement, ProjectionClause, Query,
    RolePattern, Spanned,
};

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, lit_int, lit_null, lit_real, lit_text, one_select, qual, result_col,
    select_from_one, sorted_col, table_ref,
};
use crate::lower::expr::{contains_aggregate, infer_expr_type, lower_expr, ExprScope, VarBinding};
use crate::lower::LowerOptions;
use crate::params::Parameters;
use crate::schema_state::RegisteredGraph;

use super::BoundValue;

pub(super) fn eval_mutation_with(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    with_proj: &ProjectionClause,
    incoming: &[HashMap<String, BoundValue>],
    params: &Parameters,
    options: LowerOptions,
) -> Result<Vec<HashMap<String, BoundValue>>> {
    let has_agg = with_proj.items.iter().any(|i| {
        matches!(
            i,
            turso_graph_cypher::ProjectionItem::Expression { expression, .. }
                if contains_aggregate(&expression.value)
        )
    });
    if has_agg || with_proj.distinct || !with_proj.order_by.is_empty() {
        let (rows, _) =
            eval_mutation_return(conn, graph, graph_id, with_proj, incoming, params, options)?;
        enum ColKind {
            Node,
            Edge,
            Scalar,
        }
        let mut col_meta: Vec<(String, ColKind)> = Vec::new();
        for (idx, item) in with_proj.items.iter().enumerate() {
            match item {
                turso_graph_cypher::ProjectionItem::All(_) => {
                    let mut names: Vec<String> = incoming
                        .first()
                        .map(|b| b.keys().cloned().collect())
                        .unwrap_or_default();
                    names.sort();
                    for name in names {
                        let kind = match incoming.iter().find_map(|b| b.get(&name)) {
                            Some(BoundValue::Node(_)) => ColKind::Node,
                            Some(BoundValue::Edge(_)) => ColKind::Edge,
                            _ => ColKind::Scalar,
                        };
                        col_meta.push((name, kind));
                    }
                }
                turso_graph_cypher::ProjectionItem::Expression { expression, alias } => {
                    let key =
                        alias.as_ref().map(|a| a.value.clone()).unwrap_or_else(
                            || match &expression.value {
                                Expression::Variable(v) => v.clone(),
                                _ => format!("c{idx}"),
                            },
                        );
                    let kind = if let Expression::Variable(v) = &expression.value {
                        match incoming.iter().find_map(|b| b.get(v)) {
                            Some(BoundValue::Node(_)) => ColKind::Node,
                            Some(BoundValue::Edge(_)) => ColKind::Edge,
                            _ => ColKind::Scalar,
                        }
                    } else {
                        ColKind::Scalar
                    };
                    col_meta.push((key, kind));
                }
            }
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut next = HashMap::new();
            for ((key, kind), val) in col_meta.iter().zip(row) {
                let bound = match (kind, &val) {
                    (ColKind::Node, Value::Numeric(Numeric::Integer(id))) => BoundValue::Node(*id),
                    (ColKind::Edge, Value::Numeric(Numeric::Integer(id))) => BoundValue::Edge(*id),
                    _ => BoundValue::Scalar(val),
                };
                next.insert(key.clone(), bound);
            }
            if let Some(pred) = &with_proj.predicate {
                let cond = eval_scalar_expr(conn, graph, graph_id, &pred.value, &next, params)?;
                if !value_is_truthy(&cond) {
                    continue;
                }
            }
            out.push(next);
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(incoming.len());
    for binding in incoming {
        let mut next = HashMap::new();
        for (idx, item) in with_proj.items.iter().enumerate() {
            match item {
                turso_graph_cypher::ProjectionItem::All(_) => {
                    next.extend(binding.clone());
                }
                turso_graph_cypher::ProjectionItem::Expression { expression, alias } => {
                    let key =
                        alias.as_ref().map(|a| a.value.clone()).unwrap_or_else(
                            || match &expression.value {
                                Expression::Variable(v) => v.clone(),
                                _ => format!("c{idx}"),
                            },
                        );
                    if let Expression::Variable(v) = &expression.value {
                        if let Some(existing) = binding.get(v) {
                            next.insert(key, existing.clone());
                            continue;
                        }
                    }
                    let val = eval_scalar_expr(
                        conn,
                        graph,
                        graph_id,
                        &expression.value,
                        binding,
                        params,
                    )?;
                    next.insert(key, BoundValue::Scalar(val));
                }
            }
        }
        if let Some(pred) = &with_proj.predicate {
            let cond = eval_scalar_expr(conn, graph, graph_id, &pred.value, &next, params)?;
            if !value_is_truthy(&cond) {
                continue;
            }
        }
        out.push(next);
    }
    if let Some(skip_expr) = &with_proj.skip {
        let skip_v = eval_scalar_expr(
            conn,
            graph,
            graph_id,
            &skip_expr.value,
            &HashMap::new(),
            params,
        )?;
        if let Value::Numeric(Numeric::Integer(n)) = skip_v {
            let skip_n = usize::try_from(n.max(0)).unwrap_or(0);
            if skip_n >= out.len() {
                out.clear();
            } else {
                out.drain(..skip_n);
            }
        }
    }
    if let Some(limit_expr) = &with_proj.limit {
        let limit_v = eval_scalar_expr(
            conn,
            graph,
            graph_id,
            &limit_expr.value,
            &HashMap::new(),
            params,
        )?;
        if let Value::Numeric(Numeric::Integer(n)) = limit_v {
            out.truncate(usize::try_from(n.max(0)).unwrap_or(0));
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum TargetVarKind {
    Node,
    Edge,
    Path,
}

pub(super) fn match_binding_rows(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    clause: &MatchClause,
    incoming: &[HashMap<String, BoundValue>],
    params: &Parameters,
    options: LowerOptions,
) -> Result<Vec<HashMap<String, BoundValue>>> {
    let mut target_vars: Vec<(String, TargetVarKind)> = Vec::new();
    for elem in &clause.paths.elements {
        match elem {
            PatternElement::Path(path) => collect_path_vars(path, &mut target_vars),
            PatternElement::Roles(roles) => collect_role_vars(roles, &mut target_vars),
        }
    }
    let synthetic_return = ProjectionClause {
        distinct: false,
        items: if target_vars.is_empty() {
            vec![turso_graph_cypher::ProjectionItem::Expression {
                expression: Spanned::new(
                    Expression::Literal(Literal::Integer(1)),
                    clause.paths.span,
                ),
                alias: Some(Spanned::new("_ok".to_owned(), clause.paths.span)),
            }]
        } else {
            target_vars
                .iter()
                .map(|(v, _)| turso_graph_cypher::ProjectionItem::Expression {
                    expression: Spanned::new(Expression::Variable(v.clone()), clause.paths.span),
                    alias: Some(Spanned::new(v.clone(), clause.paths.span)),
                })
                .collect()
        },
        predicate: None,
        order_by: Vec::new(),
        skip: None,
        limit: None,
    };
    let scalar_vars: Vec<String> = incoming
        .first()
        .map(|b| {
            let mut vars: Vec<String> = b
                .iter()
                .filter_map(|(k, v)| {
                    if matches!(v, BoundValue::Scalar(_))
                        && !target_vars.iter().any(|(tv, _)| tv == k)
                    {
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect();
            vars.sort();
            vars
        })
        .unwrap_or_default();

    let run_match_query =
        |base_opt: Option<&HashMap<String, BoundValue>>| -> Result<Vec<Vec<Value>>> {
            let mut clauses = Vec::with_capacity(3);
            if let Some(base) = base_opt {
                let with_items: Vec<turso_graph_cypher::ProjectionItem> = scalar_vars
                    .iter()
                    .filter_map(|v| {
                        if let Some(BoundValue::Scalar(val)) = base.get(v) {
                            Some(turso_graph_cypher::ProjectionItem::Expression {
                                expression: Spanned::new(
                                    core_value_to_cypher_expr(val),
                                    clause.paths.span,
                                ),
                                alias: Some(Spanned::new(v.clone(), clause.paths.span)),
                            })
                        } else {
                            None
                        }
                    })
                    .collect();
                if !with_items.is_empty() {
                    clauses.push(Spanned::new(
                        Clause::With(ProjectionClause {
                            distinct: false,
                            items: with_items,
                            predicate: None,
                            order_by: Vec::new(),
                            skip: None,
                            limit: None,
                        }),
                        clause.paths.span,
                    ));
                }
            }
            clauses.push(Spanned::new(
                Clause::Match(clause.clone()),
                clause.paths.span,
            ));
            clauses.push(Spanned::new(
                Clause::Return(synthetic_return.clone()),
                clause.paths.span,
            ));
            let synthetic_query = Query {
                clauses,
                unions: Vec::new(),
                span: clause.paths.span,
            };
            let compiled =
                crate::lower::read::lower_query(graph, &synthetic_query, options.clone())?;
            let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(compiled.select))?;
            bind_query_params(&mut stmt, &compiled.param_order, params)?;
            Ok(stmt.run_collect_rows()?)
        };

    let shared_rows = if scalar_vars.is_empty() {
        Some(run_match_query(None)?)
    } else {
        None
    };

    let mut out = Vec::new();
    for base in incoming {
        let per_row;
        let matched_rows = match &shared_rows {
            Some(rows) => rows,
            None => {
                per_row = run_match_query(Some(base))?;
                &per_row
            }
        };
        if target_vars.is_empty() {
            if !matched_rows.is_empty() || clause.optional {
                out.push(base.clone());
            }
            continue;
        }
        let mut matched_any = false;
        for row in matched_rows {
            let mut merged = base.clone();
            let mut compatible = true;
            for ((var_name, kind), value) in target_vars.iter().zip(row.iter()) {
                let entity = match (kind, value) {
                    (TargetVarKind::Node, Value::Numeric(Numeric::Integer(id))) => {
                        BoundValue::Node(*id)
                    }
                    (TargetVarKind::Edge, Value::Numeric(Numeric::Integer(id))) => {
                        BoundValue::Edge(*id)
                    }
                    (TargetVarKind::Path, v) => BoundValue::Scalar(v.clone()),
                    (_, Value::Null) if clause.optional => BoundValue::Scalar(Value::Null),
                    _ => {
                        compatible = false;
                        break;
                    }
                };
                if let Some(existing) = merged.get(var_name) {
                    let same = match (existing, &entity) {
                        (BoundValue::Node(a), BoundValue::Node(b))
                        | (BoundValue::Edge(a), BoundValue::Edge(b)) => a == b,
                        (BoundValue::Scalar(a), BoundValue::Scalar(b)) => a == b,
                        _ => false,
                    };
                    if !same {
                        compatible = false;
                        break;
                    }
                } else {
                    merged.insert(var_name.clone(), entity);
                }
            }
            if compatible {
                matched_any = true;
                out.push(merged);
            }
        }
        if !matched_any && clause.optional {
            let mut padded = base.clone();
            for (var_name, _) in &target_vars {
                padded
                    .entry(var_name.clone())
                    .or_insert(BoundValue::Scalar(Value::Null));
            }
            out.push(padded);
        }
    }
    Ok(out)
}

/// in VDBE so `DISTINCT`, `GROUP BY`, `ORDER BY`, `SKIP`, `LIMIT`, and
/// aggregations run in the core engine rather than in Rust.
pub(super) fn eval_mutation_return(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    _graph_id: i64,
    proj: &ProjectionClause,
    bindings: &[HashMap<String, BoundValue>],
    params: &Parameters,
    options: LowerOptions,
) -> Result<(Vec<Vec<Value>>, Vec<turso_graph_ir::ValueType>)> {
    let has_agg = proj.items.iter().any(|i| {
        matches!(
            i,
            turso_graph_cypher::ProjectionItem::Expression { expression, .. }
                if contains_aggregate(&expression.value)
        )
    });
    let has_grouping_key = proj.items.iter().any(|i| match i {
        turso_graph_cypher::ProjectionItem::All(_) => true,
        turso_graph_cypher::ProjectionItem::Expression { expression, .. } => {
            !contains_aggregate(&expression.value)
        }
    });
    if bindings.is_empty() {
        if has_agg && !has_grouping_key {
            let mut scope = ExprScope::new(options, Some(graph));
            let mut cols = Vec::with_capacity(proj.items.len());
            let mut types = Vec::with_capacity(proj.items.len());
            for item in &proj.items {
                if let turso_graph_cypher::ProjectionItem::Expression { expression, .. } = item {
                    types.push(infer_expr_type(&expression.value, &scope.vars));
                    let lowered = lower_expr(&expression.value, &mut scope)?;
                    cols.push(result_col(lowered, None));
                }
            }
            // Empty input table (WHERE 0) so SQLite aggregates yield 0 / NULL / [].
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    cols,
                    Some(ast::FromClause {
                        select: Box::new(ast::SelectTable::Select {
                            select: select_from_one(
                                None,
                                one_select(
                                    false,
                                    vec![result_col(lit_int(1), Some("_empty"))],
                                    None,
                                    Some(lit_int(0)),
                                    None,
                                ),
                                Vec::new(),
                                None,
                            ),
                            alias: Some(ast::As::As(crate::lower::ast_builder::name("_e"))),
                            lateral: false,
                        }),
                        joins: Vec::new(),
                    }),
                    None,
                    None,
                ),
                Vec::new(),
                None,
            );
            let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(sel))?;
            bind_query_params(&mut stmt, &scope.param_order, params)?;
            return Ok((stmt.run_collect_rows()?, types));
        }
        return Ok((Vec::new(), Vec::new()));
    }
    let nodes_tbl = graph.owned_nodes_table();
    let edges_tbl = graph.owned_edges_table();
    let labels_tbl = graph.owned_labels_table();

    // When the RETURN clause contains an aggregate (e.g. `RETURN count(n)` or
    // `RETURN k, collect(n.x)`), project raw per-row inputs from each binding
    // row in `inner`, then evaluate the aggregates and GROUP BY in `outer`!
    if has_agg {
        let mut all_vars: Vec<String> = Vec::new();
        for b in bindings {
            for k in b.keys() {
                if !all_vars.contains(k) {
                    all_vars.push(k.clone());
                }
            }
        }
        all_vars.sort();
        let mut shared_params = HashMap::new();
        let mut shared_param_order = Vec::new();
        let mut alias_seq = 0usize;
        let mut row_selects = Vec::with_capacity(bindings.len());

        // Project every variable as (var, _var__props, _var__labels) per binding row.
        for binding in bindings {
            let mut scope = ExprScope::new(options.clone(), Some(graph));
            scope.params = std::mem::take(&mut shared_params);
            scope.param_order = std::mem::take(&mut shared_param_order);
            scope.alias_seq = alias_seq;
            let dummy = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), Some("_one"))],
                    None,
                    None,
                    None,
                ),
                Vec::new(),
                None,
            );
            let base = Box::new(ast::SelectTable::Select {
                select: dummy,
                alias: Some(ast::As::As(crate::lower::ast_builder::name("_d"))),
                lateral: false,
            });
            let mut joins = Vec::new();
            let mut cols = Vec::new();
            for (idx, var_name) in all_vars.iter().enumerate() {
                let alias = format!("_m{idx}");
                match binding.get(var_name) {
                    Some(BoundValue::Node(node_id)) => {
                        let tbl = table_ref(&nodes_tbl, Some(&alias));
                        let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*node_id));
                        joins.push(crate::lower::ast_builder::join_left(tbl, eq));
                        cols.push(result_col(lit_int(*node_id), Some(var_name)));
                        cols.push(result_col(
                            qual(&alias, "labels"),
                            Some(&format!("_{var_name}__labels")),
                        ));
                        cols.push(result_col(
                            qual(&alias, "props"),
                            Some(&format!("_{var_name}__props")),
                        ));
                    }
                    Some(BoundValue::Edge(edge_id)) => {
                        let tbl = table_ref(&edges_tbl, Some(&alias));
                        let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*edge_id));
                        joins.push(crate::lower::ast_builder::join_left(tbl, eq));
                        cols.push(result_col(lit_int(*edge_id), Some(var_name)));
                        cols.push(result_col(
                            qual(&alias, "type"),
                            Some(&format!("_{var_name}__labels")),
                        ));
                        cols.push(result_col(
                            qual(&alias, "props"),
                            Some(&format!("_{var_name}__props")),
                        ));
                    }
                    Some(BoundValue::Scalar(val)) => {
                        cols.push(result_col(core_value_to_ast_expr(val), Some(var_name)));
                        cols.push(result_col(
                            lit_null(),
                            Some(&format!("_{var_name}__labels")),
                        ));
                        cols.push(result_col(lit_null(), Some(&format!("_{var_name}__props"))));
                    }
                    None => {
                        cols.push(result_col(lit_null(), Some(var_name)));
                        cols.push(result_col(
                            lit_null(),
                            Some(&format!("_{var_name}__labels")),
                        ));
                        cols.push(result_col(lit_null(), Some(&format!("_{var_name}__props"))));
                    }
                }
            }
            if cols.is_empty() {
                cols.push(result_col(lit_int(1), Some("_row")));
            }
            shared_params = scope.params;
            shared_param_order = scope.param_order;
            alias_seq = scope.alias_seq;
            let from = Some(ast::FromClause {
                select: base,
                joins,
            });
            row_selects.push(one_select(false, cols, from, None, None));
        }

        let mut iter = row_selects.into_iter();
        let first = iter.next().expect("bindings non-empty");
        let compounds = iter
            .map(|sel| ast::CompoundSelect {
                operator: ast::CompoundOperator::UnionAll,
                select: sel,
            })
            .collect();
        let inner = ast::Select {
            with: None,
            body: ast::SelectBody {
                select: first,
                compounds,
            },
            order_by: Vec::new(),
            limit: None,
        };

        let mut outer_scope = ExprScope::new(options, Some(graph));
        outer_scope.params = shared_params;
        outer_scope.param_order = shared_param_order;
        outer_scope.alias_seq = alias_seq;
        for var_name in &all_vars {
            let sample = bindings.iter().find_map(|b| b.get(var_name));
            let binding = match sample {
                Some(BoundValue::Node(_)) => VarBinding::OwnedNode {
                    alias: "_ret".to_owned(),
                    id_col: var_name.clone(),
                    labels_col: format!("_{var_name}__labels"),
                    props_col: format!("_{var_name}__props"),
                    labels_table: labels_tbl.clone(),
                },
                Some(BoundValue::Edge(_)) => VarBinding::OwnedEdge {
                    alias: "_ret".to_owned(),
                    id_col: var_name.clone(),
                    type_col: format!("_{var_name}__labels"),
                    src_col: var_name.clone(),
                    dst_col: var_name.clone(),
                    props_col: format!("_{var_name}__props"),
                },
                _ => VarBinding::Scalar {
                    expr: qual("_ret", var_name),
                },
            };
            outer_scope.vars.insert(var_name.clone(), binding);
        }

        let mut outer_cols = Vec::with_capacity(proj.items.len());
        let mut inferred_types = Vec::with_capacity(proj.items.len());
        let mut non_agg = Vec::new();
        for (idx, item) in proj.items.iter().enumerate() {
            if let turso_graph_cypher::ProjectionItem::Expression { expression, alias } = item {
                let col_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| format!("c{idx}"));
                inferred_types.push(infer_expr_type(&expression.value, &outer_scope.vars));
                let lowered = lower_expr(&expression.value, &mut outer_scope)?;
                if !contains_aggregate(&expression.value) {
                    non_agg.push(lowered.clone());
                }
                outer_cols.push(result_col(lowered, Some(&col_name)));
            }
        }
        let group_by = (!non_agg.is_empty()).then_some(ast::GroupBy {
            exprs: non_agg,
            having: None,
        });
        let mut order_by = Vec::new();
        for sort in &proj.order_by {
            let expr = lower_expr(&sort.expression.value, &mut outer_scope)?;
            let sort_key = outer_scope.cypher_call(
                crate::functions::FUNC_CYPHER_SORT_KEY,
                "cypher_sort_key",
                vec![expr],
            );
            order_by.push(sorted_col(sort_key, sort.descending));
        }
        let limit = match (&proj.limit, &proj.skip) {
            (Some(lim), Some(skip)) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut outer_scope)?,
                offset: Some(lower_expr(&skip.value, &mut outer_scope)?),
            }),
            (Some(lim), None) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut outer_scope)?,
                offset: None,
            }),
            (None, Some(skip)) => Some(ast::Limit {
                expr: lit_int(-1),
                offset: Some(lower_expr(&skip.value, &mut outer_scope)?),
            }),
            (None, None) => None,
        };
        let outer_sel = select_from_one(
            None,
            one_select(
                proj.distinct,
                outer_cols,
                Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Select {
                        select: inner,
                        alias: Some(ast::As::As(crate::lower::ast_builder::name("_ret"))),
                        lateral: false,
                    }),
                    joins: Vec::new(),
                }),
                None,
                group_by,
            ),
            order_by,
            limit,
        );
        let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(outer_sel))?;
        bind_query_params(&mut stmt, &outer_scope.param_order, params)?;
        return Ok((stmt.run_collect_rows()?, inferred_types));
    }

    let mut row_selects = Vec::with_capacity(bindings.len());
    let mut shared_params = HashMap::new();
    let mut shared_param_order = Vec::new();
    let mut alias_seq = 0usize;
    let mut inferred_types = Vec::new();

    for binding in bindings {
        let mut scope = ExprScope::new(options.clone(), Some(graph));
        scope.params = std::mem::take(&mut shared_params);
        scope.param_order = std::mem::take(&mut shared_param_order);
        scope.alias_seq = alias_seq;

        let dummy = select_from_one(
            None,
            one_select(
                false,
                vec![result_col(lit_int(1), Some("_one"))],
                None,
                None,
                None,
            ),
            Vec::new(),
            None,
        );
        let base = Box::new(ast::SelectTable::Select {
            select: dummy,
            alias: Some(ast::As::As(crate::lower::ast_builder::name("_d"))),
            lateral: false,
        });
        let mut joins = Vec::new();

        let mut sorted_vars = binding.iter().collect::<Vec<_>>();
        sorted_vars.sort_by(|a, b| a.0.cmp(b.0));

        for (idx, (var_name, entity)) in sorted_vars.into_iter().enumerate() {
            let alias = format!("_m{idx}");
            match entity {
                BoundValue::Node(node_id) => {
                    scope.vars.insert(
                        var_name.clone(),
                        VarBinding::owned_node_table(alias.clone(), labels_tbl.clone()),
                    );
                    let tbl = table_ref(&nodes_tbl, Some(&alias));
                    let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*node_id));
                    joins.push(crate::lower::ast_builder::join_left(tbl, eq));
                }
                BoundValue::Edge(edge_id) => {
                    scope.vars.insert(
                        var_name.clone(),
                        VarBinding::owned_edge_table(alias.clone()),
                    );
                    let tbl = table_ref(&edges_tbl, Some(&alias));
                    let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*edge_id));
                    joins.push(crate::lower::ast_builder::join_left(tbl, eq));
                }
                BoundValue::Scalar(val) => {
                    scope.vars.insert(
                        var_name.clone(),
                        VarBinding::Scalar {
                            expr: core_value_to_ast_expr(val),
                        },
                    );
                }
            }
        }

        let mut cols = Vec::with_capacity(proj.items.len());
        let record_types = inferred_types.is_empty();
        for (idx, item) in proj.items.iter().enumerate() {
            match item {
                turso_graph_cypher::ProjectionItem::Expression { expression, alias } => {
                    let col_name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| format!("c{idx}"));
                    if record_types {
                        inferred_types.push(infer_expr_type(&expression.value, &scope.vars));
                    }
                    let lowered = lower_expr(&expression.value, &mut scope)?;
                    cols.push(result_col(lowered, Some(&col_name)));
                }
                turso_graph_cypher::ProjectionItem::All(_) => {
                    let mut names = binding.keys().cloned().collect::<Vec<_>>();
                    names.sort();
                    for var_name in names {
                        let var_expr = Expression::Variable(var_name.clone());
                        if record_types {
                            inferred_types.push(infer_expr_type(&var_expr, &scope.vars));
                        }
                        let lowered = lower_expr(&var_expr, &mut scope)?;
                        cols.push(result_col(lowered, Some(&var_name)));
                    }
                }
            }
        }

        shared_params = scope.params;
        shared_param_order = scope.param_order;
        alias_seq = scope.alias_seq;

        let from = Some(ast::FromClause {
            select: base,
            joins,
        });
        row_selects.push(one_select(false, cols, from, None, None));
    }

    let mut iter = row_selects.into_iter();
    let first = iter.next().expect("bindings non-empty");
    let compounds = iter
        .map(|sel| ast::CompoundSelect {
            operator: ast::CompoundOperator::UnionAll,
            select: sel,
        })
        .collect();
    let inner = ast::Select {
        with: None,
        body: ast::SelectBody {
            select: first,
            compounds,
        },
        order_by: Vec::new(),
        limit: None,
    };

    let needs_outer = proj.distinct
        || !proj.order_by.is_empty()
        || proj.limit.is_some()
        || proj.skip.is_some()
        || proj.items.iter().any(|i| {
            matches!(
                i,
                turso_graph_cypher::ProjectionItem::Expression { expression, .. }
                    if contains_aggregate(&expression.value)
            )
        });

    let final_select = if !needs_outer {
        inner
    } else {
        let mut scope = ExprScope::new(options, Some(graph));
        scope.params = shared_params;
        scope.param_order = shared_param_order;
        let mut order_by = Vec::new();
        for sort in &proj.order_by {
            let matched_col = proj.items.iter().enumerate().find_map(|(idx, item)| {
                let turso_graph_cypher::ProjectionItem::Expression { expression, alias } = item
                else {
                    return None;
                };
                let col_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| format!("c{idx}"));
                let matches_alias = matches!(
                    &sort.expression.value,
                    Expression::Variable(v) if alias.as_ref().is_some_and(|a| a.value == *v)
                );
                if matches_alias
                    || exprs_structurally_equal(&expression.value, &sort.expression.value)
                {
                    Some(col_name)
                } else {
                    None
                }
            });
            let expr = match matched_col {
                Some(col_name) => qual("_ret", &col_name),
                None => lower_expr(&sort.expression.value, &mut scope)?,
            };
            let sort_key = scope.cypher_call(
                crate::functions::FUNC_CYPHER_SORT_KEY,
                "cypher_sort_key",
                vec![expr],
            );
            order_by.push(sorted_col(sort_key, sort.descending));
        }
        let limit = match (&proj.limit, &proj.skip) {
            (Some(lim), Some(skip)) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut scope)?,
                offset: Some(lower_expr(&skip.value, &mut scope)?),
            }),
            (Some(lim), None) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut scope)?,
                offset: None,
            }),
            (None, Some(skip)) => Some(ast::Limit {
                expr: lit_int(-1),
                offset: Some(lower_expr(&skip.value, &mut scope)?),
            }),
            (None, None) => None,
        };
        shared_param_order = scope.param_order;
        select_from_one(
            None,
            one_select(
                proj.distinct,
                vec![ast::ResultColumn::Star],
                Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Select {
                        select: inner,
                        alias: Some(ast::As::As(crate::lower::ast_builder::name("_ret"))),
                        lateral: false,
                    }),
                    joins: Vec::new(),
                }),
                None,
                None,
            ),
            order_by,
            limit,
        )
    };

    let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(final_select))?;
    bind_query_params(&mut stmt, &shared_param_order, params)?;
    Ok((stmt.run_collect_rows()?, inferred_types))
}

pub(super) fn properties_to_json(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    properties: &[(Spanned<String>, Spanned<Expression>)],
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<String> {
    let mut map = JsonMap::new();
    for (k, v) in properties {
        let jval = match expr_to_json(&v.value) {
            Ok(j) => j,
            Err(_) => {
                let val = eval_scalar_expr(conn, graph, graph_id, &v.value, binding, params)?;
                core_value_to_json(&val)
            }
        };
        if !jval.is_null() {
            map.insert(k.value.clone(), jval);
        }
    }
    Ok(JsonValue::Object(map).to_string())
}

fn expr_to_json(expr: &Expression) -> Result<JsonValue> {
    match expr {
        Expression::Literal(Literal::Null) => Ok(JsonValue::Null),
        Expression::Literal(Literal::Boolean(b)) => Ok(JsonValue::Bool(*b)),
        Expression::Literal(Literal::Integer(i)) => Ok(JsonValue::from(*i)),
        Expression::Literal(Literal::Real(f)) => serde_json::Number::from_f64(*f)
            .map(JsonValue::Number)
            .ok_or_else(|| Error::catalog("non-finite float in property literal")),
        Expression::Literal(Literal::Text(s)) => Ok(JsonValue::String(s.clone())),
        Expression::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(expr_to_json(&item.value)?);
            }
            Ok(JsonValue::Array(out))
        }
        Expression::Map(entries) => {
            let mut map = JsonMap::new();
            for (k, v) in entries {
                map.insert(k.value.clone(), expr_to_json(&v.value)?);
            }
            Ok(JsonValue::Object(map))
        }
        other => Err(Error::not_supported(format!(
            "dynamic property expression `{other:?}`"
        ))),
    }
}

pub(super) fn eval_list_expr(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    expr: &Expression,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<Vec<Value>> {
    let val = eval_scalar_expr(conn, graph, graph_id, expr, binding, params)?;
    match val {
        Value::Null => Ok(Vec::new()),
        Value::Text(s) => match serde_json::from_str::<JsonValue>(s.as_str()) {
            Ok(JsonValue::Array(items)) => Ok(items.iter().map(json_to_core_value).collect()),
            _ => Ok(vec![Value::Text(s)]),
        },
        other => Ok(vec![other]),
    }
}

pub(super) fn eval_scalar_expr(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    _graph_id: i64,
    expr: &Expression,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<Value> {
    if let Expression::Parameter(p) = expr {
        return Ok(params.get(p).cloned().unwrap_or(Value::Null));
    }
    if let Expression::Variable(v) = expr {
        if let Some(BoundValue::Scalar(val)) = binding.get(v) {
            return Ok(val.clone());
        }
    }
    if let Ok(json) = expr_to_json(expr) {
        return Ok(json_to_core_value(&json));
    }
    let nodes = graph.owned_nodes_table();
    let edges = graph.owned_edges_table();
    let labels_tbl = graph.owned_labels_table();
    let mut scope = ExprScope::new(
        LowerOptions {
            use_typed_calls: false,
            procedures: std::sync::Arc::from([]),
        },
        Some(graph),
    );
    let mut base = None;
    let mut joins = Vec::new();
    let mut conds = Vec::new();

    for (idx, (var_name, entity)) in binding.iter().enumerate() {
        let alias = format!("_s{idx}");
        match entity {
            BoundValue::Node(nid) => {
                scope.vars.insert(
                    var_name.clone(),
                    VarBinding::owned_node_table(alias.clone(), labels_tbl.clone()),
                );
                let tbl = table_ref(&nodes, Some(&alias));
                let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*nid));
                if base.is_none() {
                    base = Some(tbl);
                    conds.push(eq);
                } else {
                    joins.push(crate::lower::ast_builder::join_inner(tbl, Some(eq)));
                }
            }
            BoundValue::Edge(eid) => {
                scope.vars.insert(
                    var_name.clone(),
                    VarBinding::owned_edge_table(alias.clone()),
                );
                let tbl = table_ref(&edges, Some(&alias));
                let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*eid));
                if base.is_none() {
                    base = Some(tbl);
                    conds.push(eq);
                } else {
                    joins.push(crate::lower::ast_builder::join_inner(tbl, Some(eq)));
                }
            }
            BoundValue::Scalar(val) => {
                scope.vars.insert(
                    var_name.clone(),
                    VarBinding::Scalar {
                        expr: core_value_to_ast_expr(val),
                    },
                );
            }
        }
    }

    let lowered = lower_expr(expr, &mut scope)?;
    let from = base.map(|select| ast::FromClause { select, joins });
    let sel = select_from_one(
        None,
        one_select(
            false,
            vec![result_col(lowered, None)],
            from,
            and_all(conds),
            None,
        ),
        Vec::new(),
        None,
    );
    let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(sel))?;
    bind_query_params(&mut stmt, &scope.param_order, params)?;
    let rows = stmt.run_collect_rows()?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|mut r| r.pop())
        .unwrap_or(Value::Null))
}

pub(super) fn eval_map_json(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    expr: &Expression,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<String> {
    if let Expression::Map(entries) = expr {
        return properties_to_json(conn, graph, graph_id, entries, binding, params);
    }
    let val = eval_scalar_expr(conn, graph, graph_id, expr, binding, params)?;
    match val {
        Value::Text(s) => Ok(s.as_str().to_owned()),
        _ => Ok("{}".to_owned()),
    }
}

pub(crate) fn bind_query_params(
    stmt: &mut turso_core::Statement,
    param_order: &[String],
    params: &Parameters,
) -> Result<()> {
    for (idx, name) in param_order.iter().enumerate() {
        let value = params.get(name).cloned().unwrap_or(Value::Null);
        let pos = NonZeroUsize::new(idx + 1).expect("1-based parameter index");
        stmt.bind_at(pos, value)?;
    }
    Ok(())
}

fn core_value_to_ast_expr(val: &Value) -> Box<ast::Expr> {
    match val {
        Value::Null => lit_null(),
        Value::Numeric(Numeric::Integer(i)) => lit_int(*i),
        Value::Numeric(Numeric::Float(f)) => lit_real(f64::from(*f)),
        Value::Text(s) => lit_text(s.as_str()),
        Value::Blob(_) => lit_null(),
    }
}

pub(super) fn core_value_to_json(val: &Value) -> JsonValue {
    match val {
        Value::Null => JsonValue::Null,
        Value::Numeric(Numeric::Integer(i)) => JsonValue::from(*i),
        Value::Numeric(Numeric::Float(f)) => {
            serde_json::Number::from_f64(f64::from(*f)).map_or(JsonValue::Null, JsonValue::Number)
        }
        Value::Text(s) => {
            let text = s.as_str();
            let trimmed = text.trim();
            if (trimmed.starts_with('[') || trimmed.starts_with('{'))
                && serde_json::from_str::<JsonValue>(trimmed).is_ok()
            {
                serde_json::from_str(trimmed).unwrap_or_else(|_| JsonValue::String(text.to_owned()))
            } else {
                JsonValue::String(text.to_owned())
            }
        }
        Value::Blob(bytes) => JsonValue::Array(bytes.iter().map(|b| JsonValue::from(*b)).collect()),
    }
}

fn json_to_core_value(val: &JsonValue) -> Value {
    match val {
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
        JsonValue::Array(_) | JsonValue::Object(_) => Value::build_text(val.to_string()),
    }
}

fn value_is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Numeric(Numeric::Integer(i)) => *i != 0,
        Value::Numeric(Numeric::Float(f)) => f64::from(*f) != 0.0,
        Value::Text(s) => !s.as_str().is_empty(),
        Value::Blob(b) => !b.is_empty(),
    }
}

fn exprs_structurally_equal(a: &Expression, b: &Expression) -> bool {
    match (a, b) {
        (Expression::Literal(l1), Expression::Literal(l2)) => l1 == l2,
        (Expression::Variable(v1), Expression::Variable(v2)) => v1 == v2,
        (Expression::Parameter(p1), Expression::Parameter(p2)) => p1 == p2,
        (
            Expression::Property {
                entity: e1,
                name: n1,
            },
            Expression::Property {
                entity: e2,
                name: n2,
            },
        ) => n1.value == n2.value && exprs_structurally_equal(&e1.value, &e2.value),
        (
            Expression::Function {
                name: n1,
                arguments: a1,
                distinct: d1,
                star: s1,
            },
            Expression::Function {
                name: n2,
                arguments: a2,
                distinct: d2,
                star: s2,
            },
        ) => {
            n1.value.eq_ignore_ascii_case(&n2.value)
                && d1 == d2
                && s1 == s2
                && a1.len() == a2.len()
                && a1
                    .iter()
                    .zip(a2.iter())
                    .all(|(x, y)| exprs_structurally_equal(&x.value, &y.value))
        }
        _ => false,
    }
}

pub(super) fn core_value_to_cypher_expr(val: &Value) -> Expression {
    match val {
        Value::Null => Expression::Literal(Literal::Null),
        Value::Numeric(Numeric::Integer(i)) => Expression::Literal(Literal::Integer(*i)),
        Value::Numeric(Numeric::Float(f)) => Expression::Literal(Literal::Real(f64::from(*f))),
        Value::Text(t) => Expression::Literal(Literal::Text(t.as_str().to_owned())),
        Value::Blob(b) => {
            Expression::Literal(Literal::Text(String::from_utf8_lossy(b).into_owned()))
        }
    }
}

fn collect_path_vars(path: &PathPattern, out: &mut Vec<(String, TargetVarKind)>) {
    if let Some(pv) = &path.variable {
        if !out.iter().any(|(name, _)| name == &pv.value) {
            out.push((pv.value.clone(), TargetVarKind::Path));
        }
    }
    if let Some(v) = &path.start.variable {
        if !out.iter().any(|(name, _)| name == &v.value) {
            out.push((v.value.clone(), TargetVarKind::Node));
        }
    }
    for (rel, node) in &path.steps {
        if let Some(rv) = &rel.variable {
            if !out.iter().any(|(name, _)| name == &rv.value) {
                out.push((rv.value.clone(), TargetVarKind::Edge));
            }
        }
        if let Some(nv) = &node.variable {
            if !out.iter().any(|(name, _)| name == &nv.value) {
                out.push((nv.value.clone(), TargetVarKind::Node));
            }
        }
    }
}

fn collect_role_vars(roles: &RolePattern, out: &mut Vec<(String, TargetVarKind)>) {
    if let Some(rv) = &roles.variable {
        if !out.iter().any(|(name, _)| name == &rv.value) {
            out.push((rv.value.clone(), TargetVarKind::Edge));
        }
    }
    for arg in &roles.roles {
        if let Expression::Variable(v) = &arg.player.value {
            if !out.iter().any(|(name, _)| name == v) {
                out.push((v.clone(), TargetVarKind::Node));
            }
        }
    }
}

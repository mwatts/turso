//! Cypher mutation executor (`CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`,
//! `DETACH DELETE`, `FOREACH`, `UNWIND`, `WITH`, and n-ary `RolePattern`) over
//! minimal owned storage (`__turso_internal_g_{n,l,e,r}{id}`) and
//! `__turso_internal_g_seq`.
//!
//! Runs atomically inside `with_write_tx`, uses native JSONB (`jsonb`,
//! `jsonb_set`, `jsonb_remove`, `jsonb_patch`) for properties and labels, binds
//! `$param` parameters, and evaluates any trailing `RETURN` clause via compiled
//! `turso_ast` `SELECT` in VDBE.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::{Map as JsonMap, Value as JsonValue};
use turso_ast as ast;
use turso_core::namespace::NamespaceId;
use turso_core::{Connection, Numeric, Value};
use turso_graph_cypher::{
    Clause, CreateClause, DeleteClause, Direction, Expression, ForeachClause, Literal, MatchClause,
    MergeClause, NodePattern, PathPattern, PatternElement, ProjectionClause, PropertyTarget, Query,
    RelationshipPattern, RemoveClause, RemoveItem, RolePattern, SetClause, SetItem, Spanned,
};

use crate::catalog::{next_id, with_write_tx};
use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, lit_int, lit_null, lit_real, lit_text, one_select, qual, result_col,
    select_from_one, sorted_col, table_ref,
};
use crate::lower::expr::{contains_aggregate, infer_expr_type, lower_expr, ExprScope, VarBinding};
use crate::lower::LowerOptions;
use crate::params::Parameters;
use crate::schema_init::{
    owned_edges_table, owned_labels_table, owned_nodes_table, owned_roles_table, INTERNAL_PREFIX,
};
use crate::schema_state::RegisteredGraph;

#[derive(Debug, Clone)]
enum BoundValue {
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
                        options,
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
                exec_merge(conn, graph, graph_id, m, binding, params, options)?;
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
        Clause::Foreach(fe) => {
            for binding in rows.iter() {
                exec_foreach(
                    conn, graph, graph_id, fe, binding, known_vars, params, options,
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
                options,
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

fn validate_delete_expr(expr: &Expression, known_vars: &HashSet<String>) -> Result<()> {
    match expr {
        Expression::HasLabels { .. } => Err(Error::cypher(
            "42001",
            "InvalidDelete: cannot DELETE a label expression; use REMOVE",
        )),
        Expression::Literal(Literal::Null) => Ok(()),
        Expression::Literal(_)
        | Expression::Binary { .. }
        | Expression::Unary { .. }
        | Expression::Map(_)
        | Expression::PatternSubquery { .. }
        | Expression::PatternPredicate { .. } => Err(Error::cypher(
            "42001",
            "InvalidArgumentType: DELETE expects a node, relationship, or path",
        )),
        Expression::Variable(var) => {
            if !known_vars.contains(var) {
                return Err(Error::cypher(
                    "42001",
                    format!("UndefinedVariable: `{var}` is not defined"),
                ));
            }
            Ok(())
        }
        Expression::Property { entity, .. } => check_expr_vars_defined(&entity.value, known_vars),
        Expression::Index { base, index } => {
            check_expr_vars_defined(&base.value, known_vars)?;
            check_expr_vars_defined(&index.value, known_vars)
        }
        Expression::Slice { base, from, to } => {
            check_expr_vars_defined(&base.value, known_vars)?;
            if let Some(f) = from {
                check_expr_vars_defined(&f.value, known_vars)?;
            }
            if let Some(t) = to {
                check_expr_vars_defined(&t.value, known_vars)?;
            }
            Ok(())
        }
        _ => check_expr_vars_defined(expr, known_vars),
    }
}

fn check_expr_vars_defined(expr: &Expression, known_vars: &HashSet<String>) -> Result<()> {
    match expr {
        Expression::Variable(var) => {
            if !known_vars.contains(var) {
                return Err(Error::cypher(
                    "42001",
                    format!("UndefinedVariable: `{var}` is not defined"),
                ));
            }
            Ok(())
        }
        Expression::Property { entity, .. } => check_expr_vars_defined(&entity.value, known_vars),
        Expression::Unary { operand, .. }
        | Expression::HasLabels { operand, .. }
        | Expression::Cast { operand, .. } => check_expr_vars_defined(&operand.value, known_vars),
        Expression::Index { base, index } => {
            check_expr_vars_defined(&base.value, known_vars)?;
            check_expr_vars_defined(&index.value, known_vars)
        }
        Expression::Binary { left, right, .. } => {
            check_expr_vars_defined(&left.value, known_vars)?;
            check_expr_vars_defined(&right.value, known_vars)
        }
        Expression::Function { arguments, .. } => {
            for arg in arguments {
                check_expr_vars_defined(&arg.value, known_vars)?;
            }
            Ok(())
        }
        Expression::List(items) => {
            for item in items {
                check_expr_vars_defined(&item.value, known_vars)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn eval_mutation_with(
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

fn match_binding_rows(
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
    let synthetic_query = Query {
        clauses: vec![
            Spanned::new(Clause::Match(clause.clone()), clause.paths.span),
            Spanned::new(Clause::Return(synthetic_return), clause.paths.span),
        ],
        unions: Vec::new(),
        span: clause.paths.span,
    };
    let compiled = crate::lower::read::lower_query(graph, &synthetic_query, options)?;
    let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(compiled.select))?;
    bind_query_params(&mut stmt, &compiled.param_order, params)?;
    let matched_rows = stmt.run_collect_rows()?;

    let mut out = Vec::new();
    for base in incoming {
        if target_vars.is_empty() {
            if !matched_rows.is_empty() || clause.optional {
                out.push(base.clone());
            }
            continue;
        }
        let mut matched_any = false;
        for row in &matched_rows {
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

fn exec_create(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &CreateClause,
    binding: &mut HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    for elem in &clause.paths.elements {
        match elem {
            PatternElement::Path(path) => {
                create_path(conn, graph, graph_id, path, binding, params)?
            }
            PatternElement::Roles(roles) => {
                create_role_relation(conn, graph, graph_id, roles, binding, params)?;
            }
        }
    }
    Ok(())
}

fn create_path(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    path: &PathPattern,
    binding: &mut HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    validate_create_or_merge_path(path, binding, true)?;
    let mut prev_id = ensure_node_for_create(conn, graph, graph_id, &path.start, binding, params)?;
    let mut path_nodes = vec![prev_id];
    let mut path_rels = Vec::new();
    for (rel, next_pat) in &path.steps {
        let next_id = ensure_node_for_create(conn, graph, graph_id, next_pat, binding, params)?;
        let (src, dst) = match rel.direction {
            Direction::Outgoing | Direction::Both => (prev_id, next_id),
            Direction::Incoming => (next_id, prev_id),
        };
        let edge_id = insert_owned_edge(conn, graph, graph_id, rel, src, dst, binding, params)?;
        if let Some(var) = &rel.variable {
            binding.insert(var.value.clone(), BoundValue::Edge(edge_id));
        }
        path_nodes.push(next_id);
        path_rels.push(edge_id);
        prev_id = next_id;
    }
    if let Some(pvar) = &path.variable {
        let path_json = serde_json::json!({
            "nodes": path_nodes,
            "relationships": path_rels,
        })
        .to_string();
        binding.insert(
            pvar.value.clone(),
            BoundValue::Scalar(Value::build_text(path_json)),
        );
    }
    Ok(())
}

fn create_role_relation(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    roles: &RolePattern,
    binding: &mut HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    ensure_owned_roles_table(conn, graph_id)?;
    let rel_type = roles
        .types
        .first()
        .map(|t| t.value.clone())
        .ok_or_else(|| Error::catalog("CREATE role relation requires a relationship type"))?;
    let mut resolved_roles = Vec::with_capacity(roles.roles.len());
    for arg in &roles.roles {
        let nid =
            resolve_role_player_id(conn, graph, graph_id, &arg.player.value, binding, params)?;
        resolved_roles.push((arg.name.value.clone(), nid));
    }
    let src = resolved_roles.first().map(|(_, id)| *id).unwrap_or(0);
    let dst = resolved_roles.get(1).map(|(_, id)| *id).unwrap_or(src);

    let edge_id = next_id(conn)?;
    let edges_tbl = owned_edges_table(graph_id);
    let roles_tbl = owned_roles_table(graph_id);
    let props_json = properties_to_json(conn, graph, graph_id, &roles.properties, binding, params)?;

    let mut ins = conn.prepare_internal(format!(
        "INSERT INTO {edges_tbl} (id, type, src, dst, props) VALUES (?1, ?2, ?3, ?4, jsonb(?5))"
    ))?;
    ins.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(edge_id))?;
    ins.bind_at(
        NonZeroUsize::new(2).expect("2"),
        Value::build_text(rel_type),
    )?;
    ins.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(src))?;
    ins.bind_at(NonZeroUsize::new(4).expect("4"), Value::from_i64(dst))?;
    ins.bind_at(
        NonZeroUsize::new(5).expect("5"),
        Value::build_text(props_json),
    )?;
    ins.run_ignore_rows()?;

    for (role_name, nid) in resolved_roles {
        let mut ins_r = conn.prepare_internal(format!(
            "INSERT OR IGNORE INTO {roles_tbl} (eid, role, nid) VALUES (?1, ?2, ?3)"
        ))?;
        ins_r.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(edge_id))?;
        ins_r.bind_at(
            NonZeroUsize::new(2).expect("2"),
            Value::build_text(role_name),
        )?;
        ins_r.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(nid))?;
        ins_r.run_ignore_rows()?;
    }

    if let Some(var) = &roles.variable {
        binding.insert(var.value.clone(), BoundValue::Edge(edge_id));
    }
    Ok(())
}

fn ensure_node_for_create(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    pat: &NodePattern,
    binding: &mut HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<i64> {
    if let Some(var) = &pat.variable {
        if let Some(BoundValue::Node(existing_id)) = binding.get(&var.value) {
            return Ok(*existing_id);
        }
    }
    let id = insert_owned_node(conn, graph, graph_id, pat, binding, params)?;
    if let Some(var) = &pat.variable {
        binding.insert(var.value.clone(), BoundValue::Node(id));
    }
    Ok(id)
}

fn exec_merge(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &MergeClause,
    binding: &mut HashMap<String, BoundValue>,
    params: &Parameters,
    options: LowerOptions,
) -> Result<()> {
    if let PatternElement::Path(path) = &clause.path {
        validate_create_or_merge_path(path, binding, false)?;
    }
    // Resolve property map expressions against `binding` (e.g. `MERGE (c:City {name: person.bornIn})`)
    // before running the existence probe so outer bound variables are materialized as literals.
    let resolved_elem =
        resolve_pattern_elem_props(conn, graph, graph_id, &clause.path, binding, params)?;
    let probe_match = MatchClause {
        optional: false,
        paths: turso_graph_cypher::Pattern {
            elements: vec![resolved_elem],
            span: clause.path.span(),
        },
        predicate: None,
    };
    let existing = match_binding_rows(
        conn,
        graph,
        &probe_match,
        std::slice::from_ref(binding),
        params,
        options,
    )?;
    if let Some(found) = existing.into_iter().next() {
        *binding = found;
        if !clause.on_match.is_empty() {
            exec_set_items(conn, graph, graph_id, &clause.on_match, binding, params)?;
        }
    } else {
        match &clause.path {
            PatternElement::Path(path) => {
                create_path(conn, graph, graph_id, path, binding, params)?
            }
            PatternElement::Roles(roles) => {
                create_role_relation(conn, graph, graph_id, roles, binding, params)?;
            }
        }
        if !clause.on_create.is_empty() {
            exec_set_items(conn, graph, graph_id, &clause.on_create, binding, params)?;
        }
    }
    Ok(())
}

fn exec_set(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &SetClause,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    exec_set_items(conn, graph, graph_id, &clause.items, binding, params)
}

fn exec_set_items(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    items: &[SetItem],
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let edges = owned_edges_table(graph_id);

    for item in items {
        match item {
            SetItem::Property { target, value } => {
                let Some((table, entity_id)) =
                    resolve_property_target(conn, graph, graph_id, target, binding, params)?
                else {
                    continue;
                };
                let val_sql_val =
                    eval_scalar_expr(conn, graph, graph_id, &value.value, binding, params)?;
                let path = format!("$.{}", target.property.value);
                if matches!(val_sql_val, Value::Null) {
                    let mut stmt = conn.prepare_internal(format!(
                        "UPDATE {table} SET props = jsonb_remove(props, ?1) WHERE id = ?2"
                    ))?;
                    stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::build_text(path))?;
                    stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(entity_id))?;
                    stmt.run_ignore_rows()?;
                } else {
                    let mut stmt = conn.prepare_internal(format!(
                        "UPDATE {table} SET props = jsonb_set(props, ?1, ?2) WHERE id = ?3"
                    ))?;
                    stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::build_text(path))?;
                    stmt.bind_at(NonZeroUsize::new(2).expect("2"), val_sql_val)?;
                    stmt.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(entity_id))?;
                    stmt.run_ignore_rows()?;
                }
            }
            SetItem::Labels {
                variable,
                labels: new_labels,
            } => {
                let node_id = match binding.get(&variable.value) {
                    Some(BoundValue::Node(id)) => *id,
                    Some(BoundValue::Scalar(Value::Null)) => continue,
                    _ => {
                        return Err(Error::catalog(format!(
                            "SET labels requires bound node `{}`",
                            variable.value
                        )));
                    }
                };
                for lbl in new_labels {
                    let mut ins = conn.prepare_internal(format!(
                        "INSERT OR IGNORE INTO {labels} (label, nid) VALUES (?1, ?2)"
                    ))?;
                    ins.bind_at(
                        NonZeroUsize::new(1).expect("1"),
                        Value::build_text(lbl.value.clone()),
                    )?;
                    ins.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(node_id))?;
                    ins.run_ignore_rows()?;
                }
                let mut upd = conn.prepare_internal(format!(
                    "UPDATE {nodes} SET labels = jsonb((SELECT coalesce(json_group_array(label), '[]') \
                     FROM (SELECT label FROM {labels} WHERE nid = ?1 ORDER BY rowid))) \
                     WHERE id = ?1"
                ))?;
                upd.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                upd.run_ignore_rows()?;
            }
            SetItem::ReplaceEntity { variable, value } => {
                let (table, entity_id) = match binding.get(&variable.value) {
                    Some(BoundValue::Node(id)) => (&nodes, *id),
                    Some(BoundValue::Edge(id)) => (&edges, *id),
                    Some(BoundValue::Scalar(Value::Null)) => continue,
                    _ => {
                        return Err(Error::catalog(format!(
                            "unbound variable `{}` in SET =",
                            variable.value
                        )));
                    }
                };
                let map_json = eval_map_json(conn, graph, graph_id, &value.value, binding, params)?;
                let mut stmt = conn.prepare_internal(format!(
                    "UPDATE {table} SET props = jsonb(?1) WHERE id = ?2"
                ))?;
                stmt.bind_at(
                    NonZeroUsize::new(1).expect("1"),
                    Value::build_text(map_json),
                )?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(entity_id))?;
                stmt.run_ignore_rows()?;
            }
            SetItem::MergeEntity { variable, value } => {
                let (table, entity_id) = match binding.get(&variable.value) {
                    Some(BoundValue::Node(id)) => (&nodes, *id),
                    Some(BoundValue::Edge(id)) => (&edges, *id),
                    Some(BoundValue::Scalar(Value::Null)) => continue,
                    _ => {
                        return Err(Error::catalog(format!(
                            "unbound variable `{}` in SET +=",
                            variable.value
                        )));
                    }
                };
                let map_json = eval_map_json(conn, graph, graph_id, &value.value, binding, params)?;
                let mut stmt = conn.prepare_internal(format!(
                    "UPDATE {table} SET props = jsonb_patch(props, jsonb(?1)) WHERE id = ?2"
                ))?;
                stmt.bind_at(
                    NonZeroUsize::new(1).expect("1"),
                    Value::build_text(map_json),
                )?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(entity_id))?;
                stmt.run_ignore_rows()?;
            }
            SetItem::Roles {
                relation, roles, ..
            } => {
                let Some(BoundValue::Edge(edge_id)) = binding.get(&relation.value) else {
                    return Err(Error::catalog(format!(
                        "SET roles requires bound relationship `{}`",
                        relation.value
                    )));
                };
                ensure_owned_roles_table(conn, graph_id)?;
                let roles_tbl = owned_roles_table(graph_id);
                for arg in roles {
                    let nid = resolve_role_player_id(
                        conn,
                        graph,
                        graph_id,
                        &arg.player.value,
                        binding,
                        params,
                    )?;
                    let mut del = conn.prepare_internal(format!(
                        "DELETE FROM {roles_tbl} WHERE eid = ?1 AND role = ?2"
                    ))?;
                    del.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(*edge_id))?;
                    del.bind_at(
                        NonZeroUsize::new(2).expect("2"),
                        Value::build_text(arg.name.value.clone()),
                    )?;
                    del.run_ignore_rows()?;

                    let mut ins = conn.prepare_internal(format!(
                        "INSERT INTO {roles_tbl} (eid, role, nid) VALUES (?1, ?2, ?3)"
                    ))?;
                    ins.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(*edge_id))?;
                    ins.bind_at(
                        NonZeroUsize::new(2).expect("2"),
                        Value::build_text(arg.name.value.clone()),
                    )?;
                    ins.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(nid))?;
                    ins.run_ignore_rows()?;
                }
            }
        }
    }
    Ok(())
}

fn resolve_property_target(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    target: &PropertyTarget,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<Option<(String, i64)>> {
    let nodes = owned_nodes_table(graph_id);
    let edges = owned_edges_table(graph_id);
    if let Some(entity_expr) = &target.entity {
        if let Expression::Variable(v) = &entity_expr.value {
            if let Some(bound) = binding.get(v) {
                return match bound {
                    BoundValue::Node(id) => Ok(Some((nodes, *id))),
                    BoundValue::Edge(id) => Ok(Some((edges, *id))),
                    BoundValue::Scalar(Value::Numeric(Numeric::Integer(id))) => {
                        Ok(Some((nodes, *id)))
                    }
                    BoundValue::Scalar(Value::Null) => Ok(None),
                    BoundValue::Scalar(_) => Err(Error::catalog(format!(
                        "variable `{v}` is not a node or edge"
                    ))),
                };
            }
        }
        let val = eval_scalar_expr(conn, graph, graph_id, &entity_expr.value, binding, params)?;
        return match val {
            Value::Null => Ok(None),
            Value::Numeric(Numeric::Integer(id)) => {
                // Check whether `id` belongs to edges or nodes (nodes first).
                let mut chk = conn.prepare_internal(format!("SELECT 1 FROM {nodes} WHERE id = ?1"))?;
                chk.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))?;
                if !chk.run_collect_rows()?.is_empty() {
                    Ok(Some((nodes, id)))
                } else {
                    Ok(Some((edges, id)))
                }
            }
            _ => Err(Error::cypher(
                crate::error::STATUS_DATA_EXCEPTION,
                "InvalidArgumentType: property update target must evaluate to a node or relationship",
            )),
        };
    }
    let Some(entity) = binding.get(&target.variable.value) else {
        return Err(Error::catalog(format!(
            "unbound variable `{}` in property update",
            target.variable.value
        )));
    };
    match entity {
        BoundValue::Node(id) => Ok(Some((nodes, *id))),
        BoundValue::Edge(id) => Ok(Some((edges, *id))),
        BoundValue::Scalar(Value::Numeric(Numeric::Integer(id))) => Ok(Some((nodes, *id))),
        BoundValue::Scalar(Value::Null) => Ok(None),
        BoundValue::Scalar(_) => Err(Error::catalog(format!(
            "variable `{}` is not a node or edge",
            target.variable.value
        ))),
    }
}

fn exec_remove(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &RemoveClause,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels_tbl = owned_labels_table(graph_id);
    for item in &clause.items {
        match item {
            RemoveItem::Property(target) => {
                let Some((table, entity_id)) =
                    resolve_property_target(conn, graph, graph_id, target, binding, params)?
                else {
                    continue;
                };
                let path = format!("$.{}", target.property.value);
                let mut stmt = conn.prepare_internal(format!(
                    "UPDATE {table} SET props = jsonb_remove(props, ?1) WHERE id = ?2"
                ))?;
                stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::build_text(path))?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(entity_id))?;
                stmt.run_ignore_rows()?;
            }
            RemoveItem::Labels { variable, labels } => {
                let node_id = match binding.get(&variable.value) {
                    Some(BoundValue::Node(id)) => *id,
                    Some(BoundValue::Scalar(Value::Numeric(Numeric::Integer(id)))) => *id,
                    Some(BoundValue::Scalar(Value::Null)) => continue,
                    _ => {
                        return Err(Error::catalog(format!(
                            "REMOVE labels requires bound node `{}`",
                            variable.value
                        )));
                    }
                };
                let remove_set: std::collections::HashSet<&str> =
                    labels.iter().map(|l| l.value.as_str()).collect();
                for lbl in labels {
                    let mut del = conn.prepare_internal(format!(
                        "DELETE FROM {labels_tbl} WHERE label = ?1 AND nid = ?2"
                    ))?;
                    del.bind_at(
                        NonZeroUsize::new(1).expect("1"),
                        Value::build_text(lbl.value.clone()),
                    )?;
                    del.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(node_id))?;
                    del.run_ignore_rows()?;
                }
                let mut cur_q = conn
                    .prepare_internal(format!("SELECT json(labels) FROM {nodes} WHERE id = ?1"))?;
                cur_q.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                let mut existing: Vec<String> = cur_q
                    .run_collect_rows()?
                    .into_iter()
                    .next()
                    .and_then(|r| r.into_iter().next())
                    .and_then(|v| match v {
                        Value::Text(t) => serde_json::from_str::<Vec<String>>(t.as_str()).ok(),
                        _ => None,
                    })
                    .unwrap_or_default();
                existing.retain(|lbl| !remove_set.contains(lbl.as_str()));
                let json_arr = serde_json::to_string(&existing).unwrap_or_else(|_| "[]".to_owned());
                let mut upd = conn.prepare_internal(format!(
                    "UPDATE {nodes} SET labels = jsonb(?1) WHERE id = ?2"
                ))?;
                upd.bind_at(
                    NonZeroUsize::new(1).expect("1"),
                    Value::build_text(json_arr),
                )?;
                upd.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(node_id))?;
                upd.run_ignore_rows()?;
            }
        }
    }
    Ok(())
}

fn exec_delete(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &DeleteClause,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let edges = owned_edges_table(graph_id);
    let roles_tbl = owned_roles_table(graph_id);
    let has_roles_tbl = conn
        .current_schema()
        .get_btree_table(NamespaceId::ROOT, &roles_tbl)
        .is_some();

    let mut edges_to_delete: Vec<i64> = Vec::new();
    let mut nodes_to_delete: Vec<i64> = Vec::new();

    for expr in &clause.expressions {
        if let Expression::Variable(var) = &expr.value {
            match binding.get(var) {
                Some(BoundValue::Edge(eid)) => {
                    edges_to_delete.push(*eid);
                    continue;
                }
                Some(BoundValue::Node(nid)) => {
                    nodes_to_delete.push(*nid);
                    continue;
                }
                Some(BoundValue::Scalar(val)) => {
                    collect_delete_targets_from_value(
                        conn,
                        &nodes,
                        &edges,
                        val,
                        &mut nodes_to_delete,
                        &mut edges_to_delete,
                    )?;
                    continue;
                }
                None => continue,
            }
        }
        let val = eval_scalar_expr(conn, graph, graph_id, &expr.value, binding, params)?;
        collect_delete_targets_from_value(
            conn,
            &nodes,
            &edges,
            &val,
            &mut nodes_to_delete,
            &mut edges_to_delete,
        )?;
    }

    for edge_id in edges_to_delete {
        if has_roles_tbl {
            let mut del_r =
                conn.prepare_internal(format!("DELETE FROM {roles_tbl} WHERE eid = ?1"))?;
            del_r.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(edge_id))?;
            del_r.run_ignore_rows()?;
        }
        let mut del = conn.prepare_internal(format!("DELETE FROM {edges} WHERE id = ?1"))?;
        del.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(edge_id))?;
        del.run_ignore_rows()?;
    }

    for node_id in nodes_to_delete {
        if clause.detach {
            if has_roles_tbl {
                let mut del_r =
                    conn.prepare_internal(format!("DELETE FROM {roles_tbl} WHERE nid = ?1"))?;
                del_r.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                del_r.run_ignore_rows()?;
            }
            let mut del_edges =
                conn.prepare_internal(format!("DELETE FROM {edges} WHERE src = ?1 OR dst = ?1"))?;
            del_edges.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
            del_edges.run_ignore_rows()?;
        } else {
            let mut check = conn.prepare_internal(format!(
                "SELECT 1 FROM {edges} WHERE src = ?1 OR dst = ?1 LIMIT 1"
            ))?;
            check.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
            if !check.run_collect_rows()?.is_empty() {
                return Err(Error::cypher(
                    crate::error::STATUS_CONSTRAINT_VIOLATION,
                    format!(
                        "cannot DELETE node {node_id} with existing relationships; use DETACH DELETE"
                    ),
                ));
            }
        }
        let mut del_lbl = conn.prepare_internal(format!("DELETE FROM {labels} WHERE nid = ?1"))?;
        del_lbl.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
        del_lbl.run_ignore_rows()?;

        let mut del_node = conn.prepare_internal(format!("DELETE FROM {nodes} WHERE id = ?1"))?;
        del_node.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
        del_node.run_ignore_rows()?;
    }
    Ok(())
}

fn collect_delete_targets_from_value(
    conn: &Arc<Connection>,
    nodes: &str,
    edges: &str,
    val: &Value,
    nodes_out: &mut Vec<i64>,
    edges_out: &mut Vec<i64>,
) -> Result<()> {
    match val {
        Value::Null => Ok(()),
        Value::Numeric(Numeric::Integer(id)) => {
            let mut chk = conn.prepare_internal(format!("SELECT 1 FROM {nodes} WHERE id = ?1"))?;
            chk.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(*id))?;
            if !chk.run_collect_rows()?.is_empty() {
                nodes_out.push(*id);
            } else {
                let mut echk =
                    conn.prepare_internal(format!("SELECT 1 FROM {edges} WHERE id = ?1"))?;
                echk.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(*id))?;
                if !echk.run_collect_rows()?.is_empty() {
                    edges_out.push(*id);
                }
            }
            Ok(())
        }
        Value::Text(txt) => {
            if let Ok(json) = serde_json::from_str::<JsonValue>(txt.as_str()) {
                collect_delete_targets_from_json(conn, nodes, edges, &json, nodes_out, edges_out)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn collect_delete_targets_from_json(
    conn: &Arc<Connection>,
    nodes: &str,
    edges: &str,
    json: &JsonValue,
    nodes_out: &mut Vec<i64>,
    edges_out: &mut Vec<i64>,
) -> Result<()> {
    match json {
        JsonValue::Null => Ok(()),
        JsonValue::Number(n) => {
            if let Some(id) = n.as_i64() {
                collect_delete_targets_from_value(
                    conn,
                    nodes,
                    edges,
                    &Value::from_i64(id),
                    nodes_out,
                    edges_out,
                )?;
            }
            Ok(())
        }
        JsonValue::Array(items) => {
            for item in items {
                collect_delete_targets_from_json(conn, nodes, edges, item, nodes_out, edges_out)?;
            }
            Ok(())
        }
        JsonValue::Object(map) => {
            if let Some(JsonValue::Array(rels)) = map.get("relationships") {
                for r in rels {
                    if let Some(eid) = r.as_i64() {
                        edges_out.push(eid);
                    }
                }
            }
            if let Some(JsonValue::Array(nds)) = map.get("nodes") {
                for n in nds {
                    if let Some(nid) = n.as_i64() {
                        nodes_out.push(nid);
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Evaluates a mutation's `RETURN` clause through compiled `turso_ast` `SELECT`
/// in VDBE so `DISTINCT`, `GROUP BY`, `ORDER BY`, `SKIP`, `LIMIT`, and
/// aggregations run in the core engine rather than in Rust.
fn eval_mutation_return(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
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
    let nodes_tbl = owned_nodes_table(graph_id);
    let edges_tbl = owned_edges_table(graph_id);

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
            let mut scope = ExprScope::new(options, Some(graph));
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
                    graph_id,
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
            order_by.push(sorted_col(expr, sort.descending));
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
        let mut scope = ExprScope::new(options, Some(graph));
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
                        VarBinding::owned_node_table(alias.clone(), graph_id),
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
            order_by.push(sorted_col(expr, sort.descending));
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

fn insert_owned_node(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    pat: &NodePattern,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<i64> {
    let id = next_id(conn)?;
    let nodes = owned_nodes_table(graph_id);
    let labels_tbl = owned_labels_table(graph_id);

    let mut label_names = Vec::with_capacity(pat.labels.len());
    for l in &pat.labels {
        if !label_names.contains(&l.value) {
            label_names.push(l.value.clone());
        }
    }
    let labels_json = serde_json::to_string(&label_names).unwrap_or_else(|_| "[]".to_owned());
    let props_json = properties_to_json(conn, graph, graph_id, &pat.properties, binding, params)?;

    let mut ins = conn.prepare_internal(format!(
        "INSERT INTO {nodes} (id, labels, props) VALUES (?1, jsonb(?2), jsonb(?3))"
    ))?;
    ins.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))?;
    ins.bind_at(
        NonZeroUsize::new(2).expect("2"),
        Value::build_text(labels_json),
    )?;
    ins.bind_at(
        NonZeroUsize::new(3).expect("3"),
        Value::build_text(props_json),
    )?;
    ins.run_ignore_rows()?;

    for lbl in &label_names {
        let mut ins_lbl = conn.prepare_internal(format!(
            "INSERT OR IGNORE INTO {labels_tbl} (label, nid) VALUES (?1, ?2)"
        ))?;
        ins_lbl.bind_at(
            NonZeroUsize::new(1).expect("1"),
            Value::build_text(lbl.clone()),
        )?;
        ins_lbl.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(id))?;
        ins_lbl.run_ignore_rows()?;
    }
    Ok(id)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal owned edge insertion helper"
)]
fn insert_owned_edge(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    rel: &RelationshipPattern,
    src: i64,
    dst: i64,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<i64> {
    let rel_type = rel
        .types
        .first()
        .map(|t| t.value.clone())
        .ok_or_else(|| Error::catalog("CREATE relationship requires a relationship type"))?;
    let id = next_id(conn)?;
    let edges = owned_edges_table(graph_id);
    let props_json = properties_to_json(conn, graph, graph_id, &rel.properties, binding, params)?;

    let mut ins = conn.prepare_internal(format!(
        "INSERT INTO {edges} (id, type, src, dst, props) VALUES (?1, ?2, ?3, ?4, jsonb(?5))"
    ))?;
    ins.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))?;
    ins.bind_at(
        NonZeroUsize::new(2).expect("2"),
        Value::build_text(rel_type),
    )?;
    ins.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(src))?;
    ins.bind_at(NonZeroUsize::new(4).expect("4"), Value::from_i64(dst))?;
    ins.bind_at(
        NonZeroUsize::new(5).expect("5"),
        Value::build_text(props_json),
    )?;
    ins.run_ignore_rows()?;
    Ok(id)
}

fn ensure_owned_roles_table(conn: &Arc<Connection>, graph_id: i64) -> Result<()> {
    let roles_tbl = owned_roles_table(graph_id);
    if conn
        .current_schema()
        .get_btree_table(NamespaceId::ROOT, &roles_tbl)
        .is_some()
    {
        return Ok(());
    }
    let ddl = format!(
        "CREATE TABLE {roles_tbl} (\
            eid INTEGER NOT NULL, \
            role TEXT NOT NULL, \
            nid INTEGER NOT NULL, \
            PRIMARY KEY (eid, role, nid)\
        )"
    );
    let mut s1 = conn.prepare_engine_schema_statement(&ddl)?;
    s1.run_ignore_rows()?;
    let idx = format!("CREATE INDEX {INTERNAL_PREFIX}ri{graph_id} ON {roles_tbl} (role, nid, eid)");
    let mut s2 = conn.prepare_engine_schema_statement(&idx)?;
    s2.run_ignore_rows()?;
    Ok(())
}

fn resolve_role_player_id(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    player: &Expression,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<i64> {
    if let Expression::Variable(v) = player {
        if let Some(BoundValue::Node(id)) = binding.get(v) {
            return Ok(*id);
        }
    }
    let val = eval_scalar_expr(conn, graph, graph_id, player, binding, params)?;
    match val {
        Value::Numeric(Numeric::Integer(id)) => Ok(id),
        _ => Err(Error::catalog(
            "role player expression must resolve to a node id",
        )),
    }
}

fn properties_to_json(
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

fn eval_list_expr(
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

fn eval_scalar_expr(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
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
    let nodes = owned_nodes_table(graph_id);
    let edges = owned_edges_table(graph_id);
    let mut scope = ExprScope::new(
        LowerOptions {
            use_typed_calls: false,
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
                    VarBinding::owned_node_table(alias.clone(), graph_id),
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

fn eval_map_json(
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

fn core_value_to_json(val: &Value) -> JsonValue {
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

fn validate_create_or_merge_path(
    path: &PathPattern,
    binding: &HashMap<String, BoundValue>,
    is_create: bool,
) -> Result<()> {
    let mut local_nodes: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut local_edges: std::collections::HashSet<&str> = std::collections::HashSet::new();
    check_create_or_merge_node(
        &path.start,
        binding,
        is_create,
        &mut local_nodes,
        &local_edges,
    )?;
    for (rel, next_pat) in &path.steps {
        if rel.range.is_some() {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "CreatingVarLength: variable-length relationships are not allowed in CREATE/MERGE",
            ));
        }
        if is_create && matches!(rel.direction, Direction::Both) {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "RequiresDirectedRelationship: relationships in CREATE must be directed",
            ));
        }
        if rel.types.len() != 1 {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "InvalidRelationshipType: CREATE/MERGE relationship must have exactly one type",
            ));
        }
        if let Some(rvar) = &rel.variable {
            let rname = rvar.value.as_str();
            if local_nodes.contains(rname)
                || local_edges.contains(rname)
                || binding.contains_key(rname)
            {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!(
                        "VariableAlreadyBound: relationship variable `{rname}` is already bound"
                    ),
                ));
            }
            local_edges.insert(rname);
        }
        check_create_or_merge_node(next_pat, binding, is_create, &mut local_nodes, &local_edges)?;
    }
    Ok(())
}

fn check_create_or_merge_node<'a>(
    pat: &'a NodePattern,
    binding: &HashMap<String, BoundValue>,
    is_create: bool,
    local_nodes: &mut std::collections::HashSet<&'a str>,
    local_edges: &std::collections::HashSet<&'a str>,
) -> Result<()> {
    if let Some(var) = &pat.variable {
        let name = var.value.as_str();
        if local_edges.contains(name) {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                format!("VariableTypeConflict: `{name}` is already bound as a relationship"),
            ));
        }
        if let Some(existing) = binding.get(name) {
            if !matches!(existing, BoundValue::Node(_)) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!("VariableTypeConflict: `{name}` is not bound to a node"),
                ));
            }
            if is_create && (!pat.labels.is_empty() || !pat.properties.is_empty()) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!(
                        "VariableAlreadyBound: cannot declare labels or properties on bound variable `{name}` in CREATE"
                    ),
                ));
            }
        }
        if is_create
            && !local_nodes.insert(name)
            && (!pat.labels.is_empty() || !pat.properties.is_empty())
        {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                format!(
                    "VariableAlreadyBound: duplicate labels or properties on `{name}` in pattern"
                ),
            ));
        }
        if !is_create {
            local_nodes.insert(name);
        }
    }
    Ok(())
}

fn resolve_pattern_elem_props(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    elem: &PatternElement,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<PatternElement> {
    if binding.is_empty() {
        return Ok(elem.clone());
    }
    let eval_props = |props: &[(Spanned<String>, Spanned<Expression>)]| -> Result<Vec<(Spanned<String>, Spanned<Expression>)>> {
        let mut out = Vec::with_capacity(props.len());
        for (k, v) in props {
            let val = eval_scalar_expr(conn, graph, graph_id, &v.value, binding, params)?;
            let lit = core_value_to_cypher_expr(&val);
            out.push((k.clone(), Spanned::new(lit, v.span)));
        }
        Ok(out)
    };
    match elem {
        PatternElement::Path(path) => {
            let mut start = path.start.clone();
            if !start.properties.is_empty() {
                start.properties = eval_props(&start.properties)?;
            }
            let mut steps = Vec::with_capacity(path.steps.len());
            for (rel, node) in &path.steps {
                let mut rel_c = rel.clone();
                if !rel_c.properties.is_empty() {
                    rel_c.properties = eval_props(&rel_c.properties)?;
                }
                let mut node_c = node.clone();
                if !node_c.properties.is_empty() {
                    node_c.properties = eval_props(&node_c.properties)?;
                }
                steps.push((rel_c, node_c));
            }
            Ok(PatternElement::Path(PathPattern {
                variable: path.variable.clone(),
                start,
                steps,
                span: path.span,
            }))
        }
        PatternElement::Roles(roles) => {
            let mut roles_c = roles.clone();
            if !roles_c.properties.is_empty() {
                roles_c.properties = eval_props(&roles_c.properties)?;
            }
            Ok(PatternElement::Roles(roles_c))
        }
    }
}

fn core_value_to_cypher_expr(val: &Value) -> Expression {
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

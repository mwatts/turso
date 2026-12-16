//! Cypher mutation executor (`CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`,
//! `DETACH DELETE`) over minimal owned storage (`__turso_internal_g_{n,l,e}{id}`)
//! and `__turso_internal_g_seq`.
//!
//! Runs atomically inside `with_write_tx`, uses native JSONB (`jsonb`,
//! `jsonb_set`, `jsonb_remove`) for properties and labels, and evaluates any
//! trailing `RETURN` clause via compiled `turso_ast` `SELECT` in VDBE.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::{Map as JsonMap, Value as JsonValue};
use turso_ast as ast;
use turso_core::{Connection, Numeric, Value};
use turso_graph_cypher::{
    Clause, CreateClause, DeleteClause, Direction, Expression, Literal, MatchClause, MergeClause,
    NodePattern, PathPattern, PatternElement, ProjectionClause, Query, RelationshipPattern,
    RemoveClause, SetClause, SetItem, Spanned,
};

use crate::catalog::{next_id, with_write_tx};
use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, lit_int, one_select, qual, result_col, select_from_one, sorted_col, table_ref,
};
use crate::lower::expr::{contains_aggregate, lower_expr, ExprScope, VarBinding};
use crate::lower::LowerOptions;
use crate::schema_init::{owned_edges_table, owned_labels_table, owned_nodes_table};
use crate::schema_state::RegisteredGraph;

#[derive(Debug, Clone, Copy)]
enum BoundEntity {
    Node(i64),
    Edge(i64),
}

/// Executes a mutating Cypher `Query` atomically and returns rows from any
/// trailing `RETURN` clause.
pub(crate) fn execute_mutation(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    query: &Query,
    options: LowerOptions,
) -> Result<Vec<Vec<Value>>> {
    if !graph.owned {
        return Err(Error::not_supported(
            "Cypher mutations currently require an owned graph (`create_owned_graph`)",
        ));
    }
    let graph_id = graph.id.get() as i64;
    with_write_tx(conn, || {
        // Maintain one or more binding rows (initially one empty row if there
        // is no leading MATCH clause).
        let mut rows: Vec<HashMap<String, BoundEntity>> = vec![HashMap::new()];
        let mut return_clause: Option<&ProjectionClause> = None;

        for spanned in &query.clauses {
            match &spanned.value {
                Clause::Match(m) => {
                    rows = match_binding_rows(conn, graph, m, &rows, options)?;
                }
                Clause::Create(c) => {
                    for binding in &mut rows {
                        exec_create(conn, graph_id, c, binding)?;
                    }
                }
                Clause::Merge(m) => {
                    for binding in &mut rows {
                        exec_merge(conn, graph, graph_id, m, binding, options)?;
                    }
                }
                Clause::Set(s) => {
                    for binding in &rows {
                        exec_set(conn, graph_id, s, binding)?;
                    }
                }
                Clause::Remove(r) => {
                    for binding in &rows {
                        exec_remove(conn, graph_id, r, binding)?;
                    }
                }
                Clause::Delete(d) => {
                    for binding in &rows {
                        exec_delete(conn, graph_id, d, binding)?;
                    }
                }
                Clause::Return(ret) => {
                    return_clause = Some(ret);
                }
                other => {
                    return Err(Error::not_supported(format!(
                        "clause `{other:?}` not yet supported inside mutation pipeline"
                    )));
                }
            }
        }

        match return_clause {
            Some(ret) => eval_mutation_return(conn, graph_id, ret, &rows, options),
            None => Ok(Vec::new()),
        }
    })
}

fn match_binding_rows(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    clause: &MatchClause,
    incoming: &[HashMap<String, BoundEntity>],
    options: LowerOptions,
) -> Result<Vec<HashMap<String, BoundEntity>>> {
    // Collect variable names bound by this MATCH clause (nodes and edges).
    let mut target_vars: Vec<(String, bool)> = Vec::new();
    for elem in &clause.paths.elements {
        if let PatternElement::Path(path) = elem {
            collect_path_vars(path, &mut target_vars);
        }
    }
    if target_vars.is_empty() {
        return Ok(incoming.to_vec());
    }
    let synthetic_return = ProjectionClause {
        distinct: false,
        items: target_vars
            .iter()
            .map(|(v, _)| turso_graph_cypher::ProjectionItem::Expression {
                expression: Spanned::new(Expression::Variable(v.clone()), clause.paths.span),
                alias: Some(Spanned::new(v.clone(), clause.paths.span)),
            })
            .collect(),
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
    let select = crate::lower::read::lower_query(graph, &synthetic_query, options)?;
    let mut stmt = conn.prepare_ast_stmt(ast::Stmt::Select(select))?;
    let matched_rows = stmt.run_collect_rows()?;

    let mut out = Vec::new();
    for base in incoming {
        for row in &matched_rows {
            let mut merged = base.clone();
            let mut compatible = true;
            for ((var_name, is_edge), value) in target_vars.iter().zip(row.iter()) {
                let Value::Numeric(Numeric::Integer(id)) = value else {
                    compatible = false;
                    break;
                };
                let entity = if *is_edge {
                    BoundEntity::Edge(*id)
                } else {
                    BoundEntity::Node(*id)
                };
                if let Some(existing) = merged.get(var_name) {
                    let same = match (existing, entity) {
                        (BoundEntity::Node(a), BoundEntity::Node(b))
                        | (BoundEntity::Edge(a), BoundEntity::Edge(b)) => *a == b,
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
                out.push(merged);
            }
        }
    }
    Ok(out)
}

fn exec_create(
    conn: &Arc<Connection>,
    graph_id: i64,
    clause: &CreateClause,
    binding: &mut HashMap<String, BoundEntity>,
) -> Result<()> {
    for elem in &clause.paths.elements {
        match elem {
            PatternElement::Path(path) => create_path(conn, graph_id, path, binding)?,
            PatternElement::Roles(_) => {
                return Err(Error::not_supported(
                    "n-ary role CREATE is not yet implemented",
                ));
            }
        }
    }
    Ok(())
}

fn create_path(
    conn: &Arc<Connection>,
    graph_id: i64,
    path: &PathPattern,
    binding: &mut HashMap<String, BoundEntity>,
) -> Result<()> {
    let mut prev_id = ensure_node_for_create(conn, graph_id, &path.start, binding)?;
    for (rel, next_pat) in &path.steps {
        let next_id = ensure_node_for_create(conn, graph_id, next_pat, binding)?;
        let (src, dst) = match rel.direction {
            Direction::Outgoing | Direction::Both => (prev_id, next_id),
            Direction::Incoming => (next_id, prev_id),
        };
        let edge_id = insert_owned_edge(conn, graph_id, rel, src, dst)?;
        if let Some(var) = &rel.variable {
            binding.insert(var.value.clone(), BoundEntity::Edge(edge_id));
        }
        prev_id = next_id;
    }
    Ok(())
}

fn ensure_node_for_create(
    conn: &Arc<Connection>,
    graph_id: i64,
    pat: &NodePattern,
    binding: &mut HashMap<String, BoundEntity>,
) -> Result<i64> {
    if let Some(var) = &pat.variable {
        if let Some(BoundEntity::Node(existing_id)) = binding.get(&var.value) {
            return Ok(*existing_id);
        }
    }
    let id = insert_owned_node(conn, graph_id, pat)?;
    if let Some(var) = &pat.variable {
        binding.insert(var.value.clone(), BoundEntity::Node(id));
    }
    Ok(id)
}

fn exec_merge(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &MergeClause,
    binding: &mut HashMap<String, BoundEntity>,
    options: LowerOptions,
) -> Result<()> {
    let PatternElement::Path(path) = &clause.path else {
        return Err(Error::not_supported("n-ary MERGE is not yet implemented"));
    };
    let probe_match = MatchClause {
        optional: false,
        paths: turso_graph_cypher::Pattern {
            elements: vec![PatternElement::Path(path.clone())],
            span: path.span,
        },
        predicate: None,
    };
    let existing = match_binding_rows(
        conn,
        graph,
        &probe_match,
        std::slice::from_ref(binding),
        options,
    )?;
    if let Some(found) = existing.into_iter().next() {
        *binding = found;
        if !clause.on_match.is_empty() {
            exec_set_items(conn, graph_id, &clause.on_match, binding)?;
        }
    } else {
        create_path(conn, graph_id, path, binding)?;
        if !clause.on_create.is_empty() {
            exec_set_items(conn, graph_id, &clause.on_create, binding)?;
        }
    }
    Ok(())
}

fn exec_set(
    conn: &Arc<Connection>,
    graph_id: i64,
    clause: &SetClause,
    binding: &HashMap<String, BoundEntity>,
) -> Result<()> {
    exec_set_items(conn, graph_id, &clause.items, binding)
}

fn exec_set_items(
    conn: &Arc<Connection>,
    graph_id: i64,
    items: &[SetItem],
    binding: &HashMap<String, BoundEntity>,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let edges = owned_edges_table(graph_id);

    for item in items {
        match item {
            SetItem::Property { target, value } => {
                let entity = binding
                    .get(&target.variable.value)
                    .copied()
                    .ok_or_else(|| {
                        Error::catalog(format!(
                            "unbound variable `{}` in SET",
                            target.variable.value
                        ))
                    })?;
                let (table, entity_id) = match entity {
                    BoundEntity::Node(id) => (&nodes, id),
                    BoundEntity::Edge(id) => (&edges, id),
                };
                let val_sql_val = eval_scalar_expr(conn, graph_id, &value.value, binding)?;
                let path = format!("$.{}", target.property.value);
                let mut stmt = conn.prepare_internal(format!(
                    "UPDATE {table} SET props = jsonb_set(props, ?1, ?2) WHERE id = ?3"
                ))?;
                stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::build_text(path))?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), val_sql_val)?;
                stmt.bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(entity_id))?;
                stmt.run_ignore_rows()?;
            }
            SetItem::Labels {
                variable,
                labels: new_labels,
            } => {
                let Some(BoundEntity::Node(node_id)) = binding.get(&variable.value).copied() else {
                    return Err(Error::catalog(format!(
                        "SET labels requires bound node `{}`",
                        variable.value
                    )));
                };
                // Insert into inverted label table (ignoring duplicates) and
                // rebuild the JSONB labels array on the node row.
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
                    "UPDATE {nodes} SET labels = jsonb((SELECT json_group_array(label) \
                     FROM (SELECT label FROM {labels} WHERE nid = ?1 ORDER BY label))) \
                     WHERE id = ?1"
                ))?;
                upd.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                upd.run_ignore_rows()?;
            }
            SetItem::ReplaceEntity { variable, value } => {
                let entity = binding.get(&variable.value).copied().ok_or_else(|| {
                    Error::catalog(format!("unbound variable `{}` in SET =", variable.value))
                })?;
                let (table, entity_id) = match entity {
                    BoundEntity::Node(id) => (&nodes, id),
                    BoundEntity::Edge(id) => (&edges, id),
                };
                let map_json = eval_map_json(conn, graph_id, &value.value, binding)?;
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
                let entity = binding.get(&variable.value).copied().ok_or_else(|| {
                    Error::catalog(format!("unbound variable `{}` in SET +=", variable.value))
                })?;
                let (table, entity_id) = match entity {
                    BoundEntity::Node(id) => (&nodes, id),
                    BoundEntity::Edge(id) => (&edges, id),
                };
                let map_json = eval_map_json(conn, graph_id, &value.value, binding)?;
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
            SetItem::Roles { .. } => {
                return Err(Error::not_supported("SET roles is not yet implemented"));
            }
        }
    }
    Ok(())
}

fn exec_remove(
    conn: &Arc<Connection>,
    graph_id: i64,
    clause: &RemoveClause,
    binding: &HashMap<String, BoundEntity>,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let edges = owned_edges_table(graph_id);
    for target in &clause.items {
        let entity = binding
            .get(&target.variable.value)
            .copied()
            .ok_or_else(|| {
                Error::catalog(format!(
                    "unbound variable `{}` in REMOVE",
                    target.variable.value
                ))
            })?;
        let (table, entity_id) = match entity {
            BoundEntity::Node(id) => (&nodes, id),
            BoundEntity::Edge(id) => (&edges, id),
        };
        let path = format!("$.{}", target.property.value);
        let mut stmt = conn.prepare_internal(format!(
            "UPDATE {table} SET props = jsonb_remove(props, ?1) WHERE id = ?2"
        ))?;
        stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::build_text(path))?;
        stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(entity_id))?;
        stmt.run_ignore_rows()?;
    }
    Ok(())
}

fn exec_delete(
    conn: &Arc<Connection>,
    graph_id: i64,
    clause: &DeleteClause,
    binding: &HashMap<String, BoundEntity>,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let edges = owned_edges_table(graph_id);

    for var in &clause.variables {
        let Some(entity) = binding.get(&var.value).copied() else {
            continue;
        };
        match entity {
            BoundEntity::Edge(edge_id) => {
                let mut del =
                    conn.prepare_internal(format!("DELETE FROM {edges} WHERE id = ?1"))?;
                del.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(edge_id))?;
                del.run_ignore_rows()?;
            }
            BoundEntity::Node(node_id) => {
                if clause.detach {
                    let mut del_edges = conn.prepare_internal(format!(
                        "DELETE FROM {edges} WHERE src = ?1 OR dst = ?1"
                    ))?;
                    del_edges
                        .bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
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
                let mut del_lbl =
                    conn.prepare_internal(format!("DELETE FROM {labels} WHERE nid = ?1"))?;
                del_lbl.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                del_lbl.run_ignore_rows()?;

                let mut del_node =
                    conn.prepare_internal(format!("DELETE FROM {nodes} WHERE id = ?1"))?;
                del_node.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(node_id))?;
                del_node.run_ignore_rows()?;
            }
        }
    }
    Ok(())
}

/// Evaluates a mutation's `RETURN` clause through compiled `turso_ast` `SELECT`
/// in VDBE so `DISTINCT`, `GROUP BY`, `ORDER BY`, `SKIP`, `LIMIT`, and
/// aggregations run in the core engine rather than in Rust.
fn eval_mutation_return(
    conn: &Arc<Connection>,
    graph_id: i64,
    proj: &ProjectionClause,
    bindings: &[HashMap<String, BoundEntity>],
    options: LowerOptions,
) -> Result<Vec<Vec<Value>>> {
    if bindings.is_empty() {
        return Ok(Vec::new());
    }
    let nodes_tbl = owned_nodes_table(graph_id);
    let edges_tbl = owned_edges_table(graph_id);

    // Build one UNION ALL of per-row SELECTs wrapped in a subquery so outer
    // DISTINCT / GROUP BY / ORDER BY / SKIP / LIMIT execute natively in VDBE.
    let mut row_selects = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let mut scope = ExprScope::new(options);
        let mut base = None;
        let mut joins = Vec::new();
        let mut conds = Vec::new();

        let mut sorted_vars = binding.iter().collect::<Vec<_>>();
        sorted_vars.sort_by(|a, b| a.0.cmp(b.0));

        for (idx, (var_name, entity)) in sorted_vars.into_iter().enumerate() {
            let alias = format!("_m{idx}");
            match entity {
                BoundEntity::Node(node_id) => {
                    scope.vars.insert(
                        var_name.clone(),
                        VarBinding::OwnedNode {
                            alias: alias.clone(),
                            graph_id,
                        },
                    );
                    let tbl = table_ref(&nodes_tbl, Some(&alias));
                    let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*node_id));
                    if base.is_none() {
                        base = Some(tbl);
                        conds.push(eq);
                    } else {
                        joins.push(crate::lower::ast_builder::join_inner(tbl, Some(eq)));
                    }
                }
                BoundEntity::Edge(edge_id) => {
                    scope.vars.insert(
                        var_name.clone(),
                        VarBinding::OwnedEdge {
                            alias: alias.clone(),
                        },
                    );
                    let tbl = table_ref(&edges_tbl, Some(&alias));
                    let eq = bin(qual(&alias, "id"), ast::Operator::Equals, lit_int(*edge_id));
                    if base.is_none() {
                        base = Some(tbl);
                        conds.push(eq);
                    } else {
                        joins.push(crate::lower::ast_builder::join_inner(tbl, Some(eq)));
                    }
                }
            }
        }

        let mut cols = Vec::with_capacity(proj.items.len());
        for (idx, item) in proj.items.iter().enumerate() {
            match item {
                turso_graph_cypher::ProjectionItem::Expression { expression, alias } => {
                    let col_name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| format!("c{idx}"));
                    let lowered = lower_expr(&expression.value, &mut scope)?;
                    cols.push(result_col(lowered, Some(&col_name)));
                }
                turso_graph_cypher::ProjectionItem::All(_) => {
                    for var_name in binding.keys() {
                        let lowered =
                            lower_expr(&Expression::Variable(var_name.clone()), &mut scope)?;
                        cols.push(result_col(lowered, Some(var_name)));
                    }
                }
            }
        }

        let from = base.map(|select| ast::FromClause { select, joins });
        row_selects.push(one_select(false, cols, from, and_all(conds), None));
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
        let mut scope = ExprScope::new(options);
        let mut order_by = Vec::new();
        for sort in &proj.order_by {
            let expr = lower_expr(&sort.expression.value, &mut scope)?;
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
    Ok(stmt.run_collect_rows()?)
}

fn insert_owned_node(conn: &Arc<Connection>, graph_id: i64, pat: &NodePattern) -> Result<i64> {
    let id = next_id(conn)?;
    let nodes = owned_nodes_table(graph_id);
    let labels_tbl = owned_labels_table(graph_id);

    let mut label_names = pat
        .labels
        .iter()
        .map(|l| l.value.clone())
        .collect::<Vec<_>>();
    label_names.sort();
    label_names.dedup();
    let labels_json = serde_json::to_string(&label_names).unwrap_or_else(|_| "[]".to_owned());
    let props_json = properties_to_json(&pat.properties)?;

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

fn insert_owned_edge(
    conn: &Arc<Connection>,
    graph_id: i64,
    rel: &RelationshipPattern,
    src: i64,
    dst: i64,
) -> Result<i64> {
    let rel_type = rel
        .types
        .first()
        .map(|t| t.value.clone())
        .ok_or_else(|| Error::catalog("CREATE relationship requires a relationship type"))?;
    let id = next_id(conn)?;
    let edges = owned_edges_table(graph_id);
    let props_json = properties_to_json(&rel.properties)?;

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

fn properties_to_json(properties: &[(Spanned<String>, Spanned<Expression>)]) -> Result<String> {
    let mut map = JsonMap::new();
    for (k, v) in properties {
        map.insert(k.value.clone(), expr_to_json(&v.value)?);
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
            "dynamic property expression `{other:?}` in CREATE literal map"
        ))),
    }
}

fn eval_scalar_expr(
    conn: &Arc<Connection>,
    graph_id: i64,
    expr: &Expression,
    binding: &HashMap<String, BoundEntity>,
) -> Result<Value> {
    if let Ok(json) = expr_to_json(expr) {
        return Ok(json_to_core_value(&json));
    }
    // Evaluate arbitrary expressions (e.g. `coalesce(n.hits, 0) + 1`) via VDBE!
    let nodes = owned_nodes_table(graph_id);
    let edges = owned_edges_table(graph_id);
    let mut scope = ExprScope::new(LowerOptions {
        use_typed_calls: false,
    });
    let mut base = None;
    let mut joins = Vec::new();
    let mut conds = Vec::new();
    for (idx, (var_name, entity)) in binding.iter().enumerate() {
        let alias = format!("_s{idx}");
        let (tbl_name, entity_id, var_binding) = match entity {
            BoundEntity::Node(id) => (
                &nodes,
                *id,
                VarBinding::OwnedNode {
                    alias: alias.clone(),
                    graph_id,
                },
            ),
            BoundEntity::Edge(id) => (
                &edges,
                *id,
                VarBinding::OwnedEdge {
                    alias: alias.clone(),
                },
            ),
        };
        scope.vars.insert(var_name.clone(), var_binding);
        let tbl = table_ref(tbl_name, Some(&alias));
        let eq = bin(
            qual(&alias, "id"),
            ast::Operator::Equals,
            lit_int(entity_id),
        );
        if base.is_none() {
            base = Some(tbl);
            conds.push(eq);
        } else {
            joins.push(crate::lower::ast_builder::join_inner(tbl, Some(eq)));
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
    let rows = stmt.run_collect_rows()?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or(Value::Null))
}

fn eval_map_json(
    conn: &Arc<Connection>,
    graph_id: i64,
    expr: &Expression,
    binding: &HashMap<String, BoundEntity>,
) -> Result<String> {
    if let Ok(JsonValue::Object(map)) = expr_to_json(expr) {
        return Ok(JsonValue::Object(map).to_string());
    }
    let val = eval_scalar_expr(conn, graph_id, expr, binding)?;
    match val {
        Value::Text(t) => Ok(t.as_str().to_owned()),
        _ => Err(Error::catalog("SET = / += requires a map value")),
    }
}

fn json_to_core_value(json: &JsonValue) -> Value {
    match json {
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
        JsonValue::Array(_) | JsonValue::Object(_) => Value::build_text(json.to_string()),
    }
}

fn collect_path_vars(path: &PathPattern, out: &mut Vec<(String, bool)>) {
    if let Some(var) = &path.start.variable {
        if !out.iter().any(|(v, _)| v == &var.value) {
            out.push((var.value.clone(), false));
        }
    }
    for (rel, node) in &path.steps {
        if let Some(var) = &rel.variable {
            if !out.iter().any(|(v, _)| v == &var.value) {
                out.push((var.value.clone(), true));
            }
        }
        if let Some(var) = &node.variable {
            if !out.iter().any(|(v, _)| v == &var.value) {
                out.push((var.value.clone(), false));
            }
        }
    }
}

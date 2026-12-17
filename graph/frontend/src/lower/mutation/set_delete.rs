//! `SET`, `REMOVE`, and `DELETE` / `DETACH DELETE` mutation execution and validation.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::Value as JsonValue;
use turso_core::namespace::NamespaceId;
use turso_core::{Connection, Numeric, Value};
use turso_graph_cypher::{
    DeleteClause, Expression, Literal, PropertyTarget, RemoveClause, RemoveItem, SetClause, SetItem,
};

use crate::error::{Error, Result};
use crate::params::Parameters;
use crate::schema_init::{
    owned_edges_table, owned_labels_table, owned_nodes_table, owned_roles_table,
};
use crate::schema_state::RegisteredGraph;

use super::create_merge::{ensure_owned_roles_table, resolve_role_player_id};
use super::return_eval::{eval_map_json, eval_scalar_expr};
use super::BoundValue;

pub(super) fn validate_delete_expr(expr: &Expression, known_vars: &HashSet<String>) -> Result<()> {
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

pub(super) fn exec_set(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    graph_id: i64,
    clause: &SetClause,
    binding: &HashMap<String, BoundValue>,
    params: &Parameters,
) -> Result<()> {
    exec_set_items(conn, graph, graph_id, &clause.items, binding, params)
}

pub(super) fn exec_set_items(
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

pub(super) fn exec_remove(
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

pub(super) fn exec_delete(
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

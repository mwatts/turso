//! `CREATE` and `MERGE` mutation execution, owned entity insertion, and pattern validation.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use turso_core::namespace::NamespaceId;
use turso_core::{Connection, Numeric, Value};
use turso_graph_cypher::{
    CreateClause, Direction, Expression, MatchClause, MergeClause, NodePattern, PathPattern,
    PatternElement, RelationshipPattern, RolePattern, Spanned,
};

use crate::catalog::next_id;
use crate::error::{Error, Result};
use crate::lower::LowerOptions;
use crate::params::Parameters;
use crate::schema_init::{
    owned_edges_table, owned_labels_table, owned_nodes_table, owned_roles_table, INTERNAL_PREFIX,
};
use crate::schema_state::RegisteredGraph;

use super::return_eval::{
    core_value_to_cypher_expr, eval_scalar_expr, match_binding_rows, properties_to_json,
};
use super::set_delete::exec_set_items;
use super::BoundValue;

pub(super) fn exec_create(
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

pub(super) fn exec_merge(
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

pub(super) fn ensure_owned_roles_table(conn: &Arc<Connection>, graph_id: i64) -> Result<()> {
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

pub(super) fn resolve_role_player_id(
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
                shortest_path: path.shortest_path,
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

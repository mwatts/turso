//! CSR snapshot loader bridging canonical SQLite/owned storage tables into
//! `turso_graph_runtime::Graph` for `graph_expand` and shortest-path queries.

use std::collections::HashMap;
use std::sync::Arc;

use turso_core::{Connection, Numeric, Value};
use turso_graph_ir::{NodeId, RelationshipId, RelationshipTypeId, RoleId};
use turso_graph_runtime::{BuildLimits, EdgeInput, Graph};

use crate::error::{Error, Result};
use crate::schema_init::{owned_edges_table, owned_nodes_table};
use crate::schema_state::RegisteredGraph;

/// Default binary role identifiers used when building CSR snapshots for binary
/// edges (`start` -> `end`).
pub const DEFAULT_START_ROLE_ID: u32 = 1;
pub const DEFAULT_END_ROLE_ID: u32 = 2;

/// Builds a rebuildable CSR `Graph` snapshot from either an owned graph's
/// `__turso_internal_g_{n,e}{id}` tables or an adopted graph's SQLite tables.
pub(crate) fn build_csr_snapshot(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    limits: BuildLimits,
) -> Result<(Arc<Graph>, HashMap<String, RelationshipTypeId>)> {
    if graph.owned {
        build_owned_snapshot(conn, graph.id.get() as i64, limits)
    } else {
        build_adopted_snapshot(conn, graph, limits)
    }
}

fn build_owned_snapshot(
    conn: &Arc<Connection>,
    graph_id: i64,
    limits: BuildLimits,
) -> Result<(Arc<Graph>, HashMap<String, RelationshipTypeId>)> {
    let nodes_tbl = owned_nodes_table(graph_id);
    let edges_tbl = owned_edges_table(graph_id);
    let start_role = RoleId::new(DEFAULT_START_ROLE_ID).expect("non-zero start role");
    let end_role = RoleId::new(DEFAULT_END_ROLE_ID).expect("non-zero end role");

    let mut nodes = Vec::new();
    let mut node_stmt = conn.prepare_internal(format!("SELECT id FROM {nodes_tbl}"))?;
    for row in node_stmt.run_collect_rows()? {
        if let Some(Value::Numeric(Numeric::Integer(id))) = row.first() {
            if let Ok(raw) = u64::try_from(*id) {
                if let Ok(nid) = NodeId::new(raw) {
                    nodes.push(nid);
                }
            }
        }
    }

    let mut rel_type_ids: HashMap<String, RelationshipTypeId> = HashMap::new();
    let mut edges = Vec::new();
    let mut edge_stmt =
        conn.prepare_internal(format!("SELECT id, type, src, dst FROM {edges_tbl}"))?;
    for row in edge_stmt.run_collect_rows()? {
        let (
            Some(Value::Numeric(Numeric::Integer(eid))),
            Some(Value::Text(rel_type)),
            Some(Value::Numeric(Numeric::Integer(src))),
            Some(Value::Numeric(Numeric::Integer(dst))),
        ) = (row.first(), row.get(1), row.get(2), row.get(3))
        else {
            continue;
        };
        let next_tid = u32::try_from(rel_type_ids.len() + 1)
            .map_err(|_| Error::catalog("too many distinct relationship types in CSR snapshot"))?;
        let tid = *rel_type_ids
            .entry(rel_type.as_str().to_owned())
            .or_insert_with(|| RelationshipTypeId::new(next_tid).expect("non-zero rel type id"));
        if let (Ok(raw_rid), Ok(raw_s), Ok(raw_d)) = (
            u64::try_from(*eid),
            u64::try_from(*src),
            u64::try_from(*dst),
        ) {
            if let (Ok(rid), Ok(s), Ok(d)) = (
                RelationshipId::new(raw_rid),
                NodeId::new(raw_s),
                NodeId::new(raw_d),
            ) {
                edges.push(EdgeInput {
                    relationship: rid,
                    from_role: start_role,
                    to_role: end_role,
                    source: s,
                    target: d,
                    relationship_type: tid,
                    weight: None,
                });
            }
        }
    }

    let built = Graph::build(nodes, edges, limits)
        .map_err(|err| Error::catalog(format!("failed to build CSR snapshot: {err}")))?;
    Ok((Arc::new(built), rel_type_ids))
}

fn build_adopted_snapshot(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    limits: BuildLimits,
) -> Result<(Arc<Graph>, HashMap<String, RelationshipTypeId>)> {
    let start_role = RoleId::new(DEFAULT_START_ROLE_ID).expect("non-zero start role");
    let end_role = RoleId::new(DEFAULT_END_ROLE_ID).expect("non-zero end role");

    let mut nodes = Vec::new();
    for src in graph.node_sources() {
        let sql = format!(
            "SELECT {} FROM {}",
            quote_ident(&src.id_col),
            quote_ident(&src.table_name)
        );
        let mut stmt = conn.prepare_internal(sql)?;
        for row in stmt.run_collect_rows()? {
            if let Some(Value::Numeric(Numeric::Integer(id))) = row.first() {
                if let Ok(raw) = u64::try_from(*id) {
                    if let Ok(nid) = NodeId::new(raw) {
                        nodes.push(nid);
                    }
                }
            }
        }
    }

    let mut rel_type_ids: HashMap<String, RelationshipTypeId> = HashMap::new();
    let mut edges = Vec::new();
    let mut synthetic_eid = 1u64;

    for rel in graph.relationship_sources() {
        let start_col = rel
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case("start"))
            .or_else(|| rel.roles.first())
            .and_then(|r| r.col_name.as_deref());
        let end_col = rel
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case("end"))
            .or_else(|| rel.roles.get(1))
            .and_then(|r| r.col_name.as_deref());
        let (Some(start_col), Some(end_col)) = (start_col, end_col) else {
            continue;
        };

        let next_tid = u32::try_from(rel_type_ids.len() + 1)
            .map_err(|_| Error::catalog("too many distinct relationship types in CSR snapshot"))?;
        let tid = *rel_type_ids
            .entry(rel.name.clone())
            .or_insert_with(|| RelationshipTypeId::new(next_tid).expect("non-zero rel type id"));

        let sql = format!(
            "SELECT {}, {}, {} FROM {}",
            quote_ident(&rel.id_col),
            quote_ident(start_col),
            quote_ident(end_col),
            quote_ident(&rel.table_name),
        );
        let mut stmt = conn.prepare_internal(sql)?;
        for row in stmt.run_collect_rows()? {
            let (
                Some(Value::Numeric(Numeric::Integer(src))),
                Some(Value::Numeric(Numeric::Integer(dst))),
            ) = (row.get(1), row.get(2))
            else {
                continue;
            };
            let raw_rid = match row.first() {
                Some(Value::Numeric(Numeric::Integer(id))) if *id > 0 => {
                    u64::try_from(*id).unwrap_or(synthetic_eid)
                }
                _ => synthetic_eid,
            };
            synthetic_eid += 1;
            if let (Ok(raw_s), Ok(raw_d)) = (u64::try_from(*src), u64::try_from(*dst)) {
                if let (Ok(rid), Ok(s), Ok(d)) = (
                    RelationshipId::new(raw_rid),
                    NodeId::new(raw_s),
                    NodeId::new(raw_d),
                ) {
                    edges.push(EdgeInput {
                        relationship: rid,
                        from_role: start_role,
                        to_role: end_role,
                        source: s,
                        target: d,
                        relationship_type: tid,
                        weight: None,
                    });
                }
            }
        }
    }

    let built = Graph::build(nodes, edges, limits)
        .map_err(|err| Error::catalog(format!("failed to build CSR snapshot: {err}")))?;
    Ok((Arc::new(built), rel_type_ids))
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

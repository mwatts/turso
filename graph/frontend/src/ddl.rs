//! `CREATE GRAPH` DDL executor: materializes tables, indexes, and `MANY` role
//! spill tables, then registers the graph in `__turso_internal_g_*`.

use std::collections::HashMap;
use std::sync::Arc;

use turso_core::Connection;
use turso_graph_cypher::{GraphDdl, NodeDecl, RelationDecl};
use turso_graph_ir::RoleCardinality;

use crate::catalog::{
    register_graph, with_write_tx, GraphRegistration, NodeSourceRegistration,
    RelationshipSourceRegistration, RoleSourceRegistration,
};
use crate::error::{Error, Result};
use crate::schema_state::RegisteredGraph;

/// Executes a parsed `CREATE GRAPH` statement by creating backing SQLite tables
/// and registering all node, relationship, and role sources in the graph
/// catalog.
pub(crate) fn execute_graph_ddl(conn: &Arc<Connection>, ddl: &GraphDdl) -> Result<RegisteredGraph> {
    let mut node_tables: HashMap<String, (String, String)> = HashMap::new();
    let mut node_sources = Vec::with_capacity(ddl.nodes.len());
    let mut ddl_statements = Vec::new();

    for node in &ddl.nodes {
        let table_name = infer_node_table(node);
        let key_col = infer_key_col(node.key.as_ref().map(|k| k.value.as_str()));
        ddl_statements.push(build_node_table_sql(node, &table_name, &key_col));
        node_tables.insert(
            node.name.value.to_ascii_lowercase(),
            (node.name.value.clone(), key_col.clone()),
        );
        node_sources.push(NodeSourceRegistration {
            name: node.name.value.clone(),
            table: table_name,
            identity_column: key_col,
        });
    }

    let mut rel_sources = Vec::with_capacity(ddl.relations.len());
    for rel in &ddl.relations {
        let table_name = infer_rel_table(rel);
        let key_col = infer_key_col(rel.key.as_ref().map(|k| k.value.as_str()));

        let mut roles = Vec::with_capacity(rel.roles.len());
        let mut inline_role_cols = Vec::new();
        let mut spill_tables = Vec::new();

        for role in &rel.roles {
            let target_key = role.target.value.to_ascii_lowercase();
            let (canonical_target, _) = node_tables.get(&target_key).ok_or_else(|| {
                Error::catalog(format!(
                    "role `{}` on relation `{}` targets unknown node `{}`",
                    role.name.value, rel.name.value, role.target.value
                ))
            })?;
            if role.many {
                if role.via.is_some() {
                    return Err(Error::catalog(format!(
                        "MANY role `{}` on relation `{}` cannot specify VIA column",
                        role.name.value, rel.name.value
                    )));
                }
                let spill_table =
                    format!("{}_{}", table_name, role.name.value.to_ascii_lowercase());
                spill_tables.push(spill_table.clone());
                roles.push(RoleSourceRegistration {
                    name: role.name.value.clone(),
                    column: Some(spill_table),
                    target_node_source: Some(canonical_target.clone()),
                    discriminator_column: None,
                    cardinality: RoleCardinality::Many,
                });
            } else {
                let col_name = role
                    .via
                    .as_ref()
                    .map(|v| v.value.clone())
                    .unwrap_or_else(|| format!("{}_id", role.name.value.to_ascii_lowercase()));
                inline_role_cols.push(col_name.clone());
                roles.push(RoleSourceRegistration {
                    name: role.name.value.clone(),
                    column: Some(col_name),
                    target_node_source: Some(canonical_target.clone()),
                    discriminator_column: None,
                    cardinality: RoleCardinality::One,
                });
            }
        }

        ddl_statements.push(build_relation_table_sql(
            rel,
            &table_name,
            &key_col,
            &inline_role_cols,
        ));
        for col in &inline_role_cols {
            let idx_name = format!("idx_{table_name}_{col}");
            ddl_statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {idx} ON {tbl} ({c})",
                idx = quote_ident(&idx_name),
                tbl = quote_ident(&table_name),
                c = quote_ident(col),
            ));
        }
        for spill in &spill_tables {
            ddl_statements.push(format!(
                "CREATE TABLE IF NOT EXISTS {tbl} (\
                    rel_id INTEGER NOT NULL, \
                    node_id INTEGER NOT NULL, \
                    PRIMARY KEY (rel_id, node_id)\
                )",
                tbl = quote_ident(spill),
            ));
            let idx_name = format!("idx_{spill}_node");
            ddl_statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {idx} ON {tbl} (node_id, rel_id)",
                idx = quote_ident(&idx_name),
                tbl = quote_ident(spill),
            ));
        }

        rel_sources.push(RelationshipSourceRegistration {
            name: rel.name.value.clone(),
            table: table_name,
            identity_column: key_col,
            roles,
        });
    }

    with_write_tx(conn, || {
        for sql in &ddl_statements {
            let mut stmt = conn.prepare_engine_schema_statement(sql)?;
            stmt.run_ignore_rows()?;
        }
        Ok(())
    })?;

    let registration = GraphRegistration {
        name: ddl.name.value.clone(),
        node_sources,
        relationship_sources: rel_sources,
    };
    register_graph(conn, &registration)
}

fn infer_node_table(node: &NodeDecl) -> String {
    node.table
        .as_ref()
        .map(|t| t.value.clone())
        .unwrap_or_else(|| node.name.value.to_ascii_lowercase())
}

fn infer_rel_table(rel: &RelationDecl) -> String {
    rel.table
        .as_ref()
        .map(|t| t.value.clone())
        .unwrap_or_else(|| rel.name.value.to_ascii_lowercase())
}

fn infer_key_col(explicit: Option<&str>) -> String {
    explicit.unwrap_or("id").to_owned()
}

fn build_node_table_sql(node: &NodeDecl, table_name: &str, key_col: &str) -> String {
    let mut cols = Vec::new();
    let has_key = node
        .columns
        .iter()
        .any(|c| c.name.value.eq_ignore_ascii_case(key_col));
    if !has_key {
        cols.push(format!("{} INTEGER PRIMARY KEY", quote_ident(key_col)));
    }
    for col in &node.columns {
        if col.name.value.eq_ignore_ascii_case(key_col) {
            cols.push(format!(
                "{} {} PRIMARY KEY",
                quote_ident(&col.name.value),
                col.column_type.value
            ));
        } else {
            cols.push(format!(
                "{} {}",
                quote_ident(&col.name.value),
                col.column_type.value
            ));
        }
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {} ({})",
        quote_ident(table_name),
        cols.join(", ")
    )
}

fn build_relation_table_sql(
    rel: &RelationDecl,
    table_name: &str,
    key_col: &str,
    inline_role_cols: &[String],
) -> String {
    let mut cols = Vec::new();
    let has_key = rel
        .columns
        .iter()
        .any(|c| c.name.value.eq_ignore_ascii_case(key_col));
    if !has_key {
        cols.push(format!("{} INTEGER PRIMARY KEY", quote_ident(key_col)));
    }
    for col in inline_role_cols {
        if !rel
            .columns
            .iter()
            .any(|c| c.name.value.eq_ignore_ascii_case(col))
        {
            cols.push(format!("{} INTEGER NOT NULL", quote_ident(col)));
        }
    }
    for col in &rel.columns {
        if col.name.value.eq_ignore_ascii_case(key_col) {
            cols.push(format!(
                "{} {} PRIMARY KEY",
                quote_ident(&col.name.value),
                col.column_type.value
            ));
        } else {
            cols.push(format!(
                "{} {}",
                quote_ident(&col.name.value),
                col.column_type.value
            ));
        }
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {} ({})",
        quote_ident(table_name),
        cols.join(", ")
    )
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

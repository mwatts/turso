//! Graph catalog implementation (`turso_core::dialect::Catalog`) and
//! registration operations for both `DialectHost` and `AttachHost`.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use turso_core::dialect::{Catalog, CatalogCmd, CmdContext, SqliteCatalog};
use turso_core::namespace::NamespaceId;
use turso_core::schema::Table;
use turso_core::{
    Connection, IOResult, LoadStep, ProgramBuilder, ReparseSchemaState, Value, MAIN_DB_ID,
};
use turso_graph_ir::{GraphId, RoleCardinality, RoleId, SourceTableId};

use crate::error::{Error, Result};
use crate::schema_init::{
    owned_edges_table_for_prefix, owned_graph_storage_statements, owned_nodes_table_for_prefix,
    unique_owned_graph_prefix, EXT_TABLE, GRAPHS_TABLE, ROLES_TABLE, SEQ_NAME, SOURCES_TABLE,
};
use crate::schema_state::{
    cardinality_str, parse_cardinality, ExtensionRecord, RegisteredGraph, RegisteredRole,
    RegisteredSource, SchemaState, SourceKind,
};

/// Registration specification for one node source table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSourceRegistration {
    pub name: String,
    pub table: String,
    pub identity_column: String,
}

/// Registration specification for one role on a relationship source table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSourceRegistration {
    pub name: String,
    pub column: Option<String>,
    pub target_node_source: Option<String>,
    pub discriminator_column: Option<String>,
    pub cardinality: RoleCardinality,
}

/// Registration specification for one relationship source table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipSourceRegistration {
    pub name: String,
    pub table: String,
    pub identity_column: String,
    pub roles: Vec<RoleSourceRegistration>,
}

impl RelationshipSourceRegistration {
    /// Convenience constructor for standard binary (`start` -> `end`) edges.
    pub fn binary(
        name: impl Into<String>,
        table: impl Into<String>,
        identity_column: impl Into<String>,
        start_column: impl Into<String>,
        end_column: impl Into<String>,
        start_node_source: impl Into<String>,
        end_node_source: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            table: table.into(),
            identity_column: identity_column.into(),
            roles: vec![
                RoleSourceRegistration {
                    name: "start".to_owned(),
                    column: Some(start_column.into()),
                    target_node_source: Some(start_node_source.into()),
                    discriminator_column: None,
                    cardinality: RoleCardinality::One,
                },
                RoleSourceRegistration {
                    name: "end".to_owned(),
                    column: Some(end_column.into()),
                    target_node_source: Some(end_node_source.into()),
                    discriminator_column: None,
                    cardinality: RoleCardinality::One,
                },
            ],
        }
    }
}

/// Complete registration input for adopting existing tables into a graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRegistration {
    pub name: String,
    pub node_sources: Vec<NodeSourceRegistration>,
    pub relationship_sources: Vec<RelationshipSourceRegistration>,
}

/// Graph dialect catalog delegating core SQLite DDL to `SqliteCatalog` and
/// loading `__turso_internal_g_*` into `Schema.dialect_schema`.
#[derive(Debug, Default)]
pub(crate) struct GraphCatalog;

impl Catalog for GraphCatalog {
    fn emit(
        &self,
        program: &mut ProgramBuilder,
        ctx: &CmdContext<'_>,
        cmd: &CatalogCmd<'_>,
    ) -> turso_core::Result<()> {
        SqliteCatalog.emit(program, ctx, cmd)
    }

    fn load_steps(&self) -> Vec<Box<dyn LoadStep>> {
        crate::schema_state::load_steps()
    }
}

/// Creates a new owned graph backed by user domain tables
/// (`g_<graph>_{nodes,labels,edges}`, plus optional `g_<graph>_roles` for
/// `Many` roles) and records it in `__turso_internal_g_{graphs,sources,roles}`.
pub(crate) fn create_owned_graph(
    conn: &Arc<Connection>,
    name: &str,
    include_many_roles: bool,
) -> Result<RegisteredGraph> {
    if name.trim().is_empty() {
        return Err(Error::catalog("graph name must not be empty"));
    }
    let graph = with_write_tx(conn, || {
        let graph_id = next_id(conn)?;
        let prefix = conn.with_schema(MAIN_DB_ID, |schema| {
            unique_owned_graph_prefix(schema, name, graph_id)
        });
        for sql in owned_graph_storage_statements(&prefix, include_many_roles) {
            let mut stmt = conn.prepare_engine_schema_statement(&sql)?;
            stmt.run_ignore_rows()?;
        }
        let nodes_table = owned_nodes_table_for_prefix(&prefix);
        let edges_table = owned_edges_table_for_prefix(&prefix);
        let registration = GraphRegistration {
            name: name.to_owned(),
            node_sources: vec![NodeSourceRegistration {
                name: "node".to_owned(),
                table: nodes_table,
                identity_column: "id".to_owned(),
            }],
            relationship_sources: vec![RelationshipSourceRegistration::binary(
                "edge",
                edges_table,
                "id",
                "src",
                "dst",
                "node",
                "node",
            )],
        };
        insert_graph_rows(conn, graph_id, true, &registration)
    })?;
    reload_dialect_schema(conn)?;
    Ok(graph)
}

/// Registers an existing set of SQL tables as a named graph in
/// `__turso_internal_g_{graphs,sources,roles}`.
pub(crate) fn register_graph(
    conn: &Arc<Connection>,
    registration: &GraphRegistration,
) -> Result<RegisteredGraph> {
    if registration.name.trim().is_empty() {
        return Err(Error::catalog("graph name must not be empty"));
    }
    validate_tables_exist(conn, registration)?;
    let graph = with_write_tx(conn, || {
        let graph_id = next_id(conn)?;
        insert_graph_rows(conn, graph_id, false, registration)
    })?;
    reload_dialect_schema(conn)?;
    Ok(graph)
}

/// Drops a registered graph's catalog rows (and owned storage tables if any).
pub(crate) fn drop_graph(conn: &Arc<Connection>, name: &str) -> Result<bool> {
    let state = load_catalog_from_tables(conn)?;
    let Some(graph) = state.graph_by_name(name) else {
        return Ok(false);
    };
    let graph_id = graph.id.get() as i64;
    let source_ids = graph
        .sources
        .iter()
        .map(|s| s.id.get() as i64)
        .collect::<Vec<_>>();
    let owned = graph.owned;
    with_write_tx(conn, || {
        for source_id in &source_ids {
            let mut stmt =
                conn.prepare_internal(format!("DELETE FROM {ROLES_TABLE} WHERE source_id = ?1"))?;
            stmt.bind_at(
                NonZeroUsize::new(1).expect("1 > 0"),
                Value::from_i64(*source_id),
            )?;
            stmt.run_ignore_rows()?;
        }
        for sql in [
            format!("DELETE FROM {SOURCES_TABLE} WHERE graph_id = ?1"),
            format!("DELETE FROM {EXT_TABLE} WHERE graph_id = ?1"),
            format!("DELETE FROM {GRAPHS_TABLE} WHERE id = ?1"),
        ] {
            let mut stmt = conn.prepare_internal(&sql)?;
            stmt.bind_at(
                NonZeroUsize::new(1).expect("1 > 0"),
                Value::from_i64(graph_id),
            )?;
            stmt.run_ignore_rows()?;
        }
        if owned {
            let mut drop_tables = vec![
                graph.owned_roles_table(),
                graph.owned_edges_table(),
                graph.owned_labels_table(),
                graph.owned_nodes_table(),
            ];
            for ext in &graph.extensions {
                if ext.kind == "fts" {
                    if let Ok(reg) =
                        serde_json::from_slice::<crate::fts::RegisteredFtsIndex>(&ext.body)
                    {
                        if reg.managed_companion {
                            drop_tables.push(reg.physical_table);
                        }
                    }
                }
            }
            for table in drop_tables {
                let exists = conn.with_schema(MAIN_DB_ID, |schema| {
                    schema.get_btree_table(NamespaceId::ROOT, &table).is_some()
                });
                if exists {
                    let mut stmt =
                        conn.prepare_engine_schema_statement(&format!("DROP TABLE {table}"))?;
                    stmt.run_ignore_rows()?;
                }
            }
        }
        Ok(())
    })?;
    reload_dialect_schema(conn)?;
    Ok(true)
}

/// Inserts or replaces one extension payload in `__turso_internal_g_ext` and
/// increments the graph's `generation`.
pub(crate) fn upsert_extension(
    conn: &Arc<Connection>,
    graph_id: GraphId,
    kind: &str,
    name: &str,
    body: &[u8],
) -> Result<()> {
    with_write_tx(conn, || {
        let mut del = conn.prepare_internal(format!(
            "DELETE FROM {EXT_TABLE} WHERE graph_id = ?1 AND kind = ?2 AND name = ?3"
        ))?;
        del.bind_at(
            NonZeroUsize::new(1).expect("1"),
            Value::from_i64(graph_id.get() as i64),
        )?;
        del.bind_at(
            NonZeroUsize::new(2).expect("2"),
            Value::build_text(kind.to_owned()),
        )?;
        del.bind_at(
            NonZeroUsize::new(3).expect("3"),
            Value::build_text(name.to_owned()),
        )?;
        del.run_ignore_rows()?;

        let mut ins = conn.prepare_internal(format!(
            "INSERT INTO {EXT_TABLE} (graph_id, kind, name, body) VALUES (?1, ?2, ?3, ?4)"
        ))?;
        ins.bind_at(
            NonZeroUsize::new(1).expect("1"),
            Value::from_i64(graph_id.get() as i64),
        )?;
        ins.bind_at(
            NonZeroUsize::new(2).expect("2"),
            Value::build_text(kind.to_owned()),
        )?;
        ins.bind_at(
            NonZeroUsize::new(3).expect("3"),
            Value::build_text(name.to_owned()),
        )?;
        ins.bind_at(NonZeroUsize::new(4).expect("4"), Value::Blob(body.to_vec()))?;
        ins.run_ignore_rows()?;

        let mut bump = conn.prepare_internal(format!(
            "UPDATE {GRAPHS_TABLE} SET generation = generation + 1 WHERE id = ?1"
        ))?;
        bump.bind_at(
            NonZeroUsize::new(1).expect("1"),
            Value::from_i64(graph_id.get() as i64),
        )?;
        bump.run_ignore_rows()?;
        Ok(())
    })?;
    reload_dialect_schema(conn)?;
    Ok(())
}

/// Loads `SchemaState` from `__turso_internal_g_{graphs,sources,roles,ext}`
/// directly over `Connection::prepare_internal`. Used by `AttachHost` where
/// `SqliteDialect` does not run `GraphCatalog::load_steps()`.
pub(crate) fn load_catalog_from_tables(conn: &Arc<Connection>) -> Result<SchemaState> {
    let has_graphs_table = conn.with_schema(MAIN_DB_ID, |schema| {
        schema
            .get_btree_table(NamespaceId::ROOT, GRAPHS_TABLE)
            .is_some()
    });
    if !has_graphs_table {
        return Ok(SchemaState::default());
    }
    let mut graphs: HashMap<i64, RegisteredGraph> = HashMap::new();
    let mut graph_order: Vec<i64> = Vec::new();
    let mut stmt = conn.prepare_internal(format!(
        "SELECT id, name, generation, owned FROM {GRAPHS_TABLE} ORDER BY id"
    ))?;
    for row in stmt.run_collect_rows()? {
        let id = row_i64(&row, 0)?;
        let name = row_text(&row, 1)?;
        let generation = row_i64(&row, 2)?;
        let owned = row_i64(&row, 3)? != 0;
        graph_order.push(id);
        graphs.insert(
            id,
            RegisteredGraph {
                id: graph_id_from_i64(id)?,
                name,
                generation,
                owned,
                sources: Vec::new(),
                extensions: Vec::new(),
            },
        );
    }

    let mut source_to_graph: HashMap<i64, (i64, usize)> = HashMap::new();
    let mut stmt = conn.prepare_internal(format!(
        "SELECT id, graph_id, kind, name, table_name, id_col \
         FROM {SOURCES_TABLE} ORDER BY graph_id, id"
    ))?;
    for row in stmt.run_collect_rows()? {
        let id = row_i64(&row, 0)?;
        let graph_id = row_i64(&row, 1)?;
        let kind_str = row_text(&row, 2)?;
        let kind = SourceKind::parse(&kind_str)
            .ok_or_else(|| Error::catalog(format!("invalid source kind `{kind_str}`")))?;
        let name = row_text(&row, 3)?;
        let table_name = row_text(&row, 4)?;
        let id_col = row_text(&row, 5)?;
        if let Some(graph) = graphs.get_mut(&graph_id) {
            let idx = graph.sources.len();
            graph.sources.push(RegisteredSource {
                id: source_id_from_i64(id)?,
                kind,
                name,
                table_name,
                id_col,
                roles: Vec::new(),
            });
            source_to_graph.insert(id, (graph_id, idx));
        }
    }

    let mut stmt = conn.prepare_internal(format!(
        "SELECT id, source_id, ordinal, name, col_name, target_source_id, \
                discriminator_col, cardinality \
         FROM {ROLES_TABLE} ORDER BY source_id, ordinal, id"
    ))?;
    for row in stmt.run_collect_rows()? {
        let id = row_i64(&row, 0)?;
        let source_id = row_i64(&row, 1)?;
        let ordinal = row_i64(&row, 2)? as usize;
        let name = row_text(&row, 3)?;
        let col_name = row_opt_text(&row, 4)?;
        let target_source_id = row_opt_i64(&row, 5)?.map(source_id_from_i64).transpose()?;
        let discriminator_col = row_opt_text(&row, 6)?;
        let cardinality = parse_cardinality(&row_text(&row, 7)?)?;
        if let Some(&(graph_id, source_idx)) = source_to_graph.get(&source_id) {
            if let Some(graph) = graphs.get_mut(&graph_id) {
                if let Some(source) = graph.sources.get_mut(source_idx) {
                    source.roles.push(RegisteredRole {
                        id: role_id_from_i64(id)?,
                        ordinal,
                        name,
                        col_name,
                        target_source_id,
                        discriminator_col,
                        cardinality,
                    });
                }
            }
        }
    }

    let mut stmt = conn.prepare_internal(format!(
        "SELECT graph_id, kind, name, body FROM {EXT_TABLE} ORDER BY graph_id, kind, name"
    ))?;
    for row in stmt.run_collect_rows()? {
        let graph_id = row_i64(&row, 0)?;
        let kind = row_text(&row, 1)?;
        let name = row_text(&row, 2)?;
        let body = row_blob(&row, 3)?;
        if let Some(graph) = graphs.get_mut(&graph_id) {
            graph.extensions.push(ExtensionRecord { kind, name, body });
        }
    }

    let ordered = graph_order
        .into_iter()
        .filter_map(|id| graphs.remove(&id))
        .collect();
    Ok(SchemaState { graphs: ordered })
}

/// Zero-DDL schema-inferred graph projection built directly from `turso_core`'s
/// live `Schema` (`BTreeTable` columns, primary keys, and `foreign_keys`).
///
/// Works on any existing SQLite database (including read-only databases)
/// without writing any `__turso_internal_g_*` tables.
pub(crate) fn infer_graph_from_schema(conn: &Connection, graph_name: &str) -> SchemaState {
    conn.with_schema(MAIN_DB_ID, |schema| {
        let mut user_tables = schema
            .tables(NamespaceId::ROOT)
            .filter_map(|table| match table.as_ref() {
                Table::BTree(btree)
                    if !turso_core::schema::is_system_table(btree.name.as_str()) =>
                {
                    Some(btree.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        user_tables.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));

        let mut next_source_id = 1u64;
        let mut next_role_id = 1u32;
        let mut node_table_ids: HashMap<String, SourceTableId> = HashMap::new();
        let mut sources = Vec::new();

        // Tables with 2+ foreign keys are treated as join/edge tables; others
        // are projected as node sources (and single-FK columns become edges too).
        for table in &user_tables {
            if table.foreign_keys.len() >= 2 {
                continue;
            }
            let id = SourceTableId::new(next_source_id).expect("non-zero source id");
            next_source_id += 1;
            let id_col = infer_identity_column(table);
            let table_name = table.name.as_str().to_owned();
            node_table_ids.insert(table_name.to_ascii_lowercase(), id);
            sources.push(RegisteredSource {
                id,
                kind: SourceKind::Node,
                name: table_name.clone(),
                table_name,
                id_col,
                roles: Vec::new(),
            });
        }

        // Project join tables (>= 2 FKs) as relationship sources.
        for table in &user_tables {
            if table.foreign_keys.len() < 2 {
                continue;
            }
            let source_id = SourceTableId::new(next_source_id).expect("non-zero source id");
            next_source_id += 1;
            let id_col = infer_identity_column(table);
            let table_name = table.name.as_str().to_owned();
            let mut roles = Vec::new();
            for (ordinal, fk) in table.foreign_keys.iter().enumerate() {
                let role_name = match ordinal {
                    0 => "start".to_owned(),
                    1 => "end".to_owned(),
                    idx => format!("role_{idx}"),
                };
                let target = node_table_ids
                    .get(&fk.parent_table.as_str().to_ascii_lowercase())
                    .copied();
                roles.push(RegisteredRole {
                    id: RoleId::new(next_role_id).expect("non-zero role id"),
                    ordinal,
                    name: role_name,
                    col_name: fk.child_columns.first().map(|c| c.as_str().to_owned()),
                    target_source_id: target,
                    discriminator_col: None,
                    cardinality: RoleCardinality::One,
                });
                next_role_id += 1;
            }
            sources.push(RegisteredSource {
                id: source_id,
                kind: SourceKind::Relationship,
                name: table_name.clone(),
                table_name,
                id_col,
                roles,
            });
        }

        // Also project single-FK references on node tables as directed edges.
        for table in &user_tables {
            if table.foreign_keys.len() != 1 {
                continue;
            }
            let fk = &table.foreign_keys[0];
            let table_name = table.name.as_str().to_owned();
            let Some(&start_id) = node_table_ids.get(&table_name.to_ascii_lowercase()) else {
                continue;
            };
            let parent_name = fk.parent_table.as_str();
            let Some(&end_id) = node_table_ids.get(&parent_name.to_ascii_lowercase()) else {
                continue;
            };
            let fk_col = fk
                .child_columns
                .first()
                .map(|c| c.as_str().to_owned())
                .unwrap_or_default();
            let rel_name = format!("{table_name}_{parent_name}");
            let source_id = SourceTableId::new(next_source_id).expect("non-zero source id");
            next_source_id += 1;
            let start_role = RegisteredRole {
                id: RoleId::new(next_role_id).expect("non-zero role id"),
                ordinal: 0,
                name: "start".to_owned(),
                col_name: Some(infer_identity_column(table)),
                target_source_id: Some(start_id),
                discriminator_col: None,
                cardinality: RoleCardinality::One,
            };
            next_role_id += 1;
            let end_role = RegisteredRole {
                id: RoleId::new(next_role_id).expect("non-zero role id"),
                ordinal: 1,
                name: "end".to_owned(),
                col_name: Some(fk_col),
                target_source_id: Some(end_id),
                discriminator_col: None,
                cardinality: RoleCardinality::One,
            };
            next_role_id += 1;
            sources.push(RegisteredSource {
                id: source_id,
                kind: SourceKind::Relationship,
                name: rel_name,
                table_name,
                id_col: infer_identity_column(table),
                roles: vec![start_role, end_role],
            });
        }

        SchemaState {
            graphs: vec![RegisteredGraph {
                id: GraphId::new(1).expect("1 is non-zero"),
                name: graph_name.to_owned(),
                generation: i64::from(schema.schema_version),
                owned: false,
                sources,
                extensions: Vec::new(),
            }],
        }
    })
}

fn insert_graph_rows(
    conn: &Arc<Connection>,
    graph_id: i64,
    owned: bool,
    registration: &GraphRegistration,
) -> Result<RegisteredGraph> {
    let mut stmt = conn.prepare_internal(format!(
        "INSERT INTO {GRAPHS_TABLE} (id, name, generation, owned) VALUES (?1, ?2, 1, ?3)"
    ))?;
    stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(graph_id))?;
    stmt.bind_at(
        NonZeroUsize::new(2).expect("2"),
        Value::build_text(registration.name.clone()),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(3).expect("3"),
        Value::from_i64(i64::from(owned)),
    )?;
    stmt.run_ignore_rows()?;

    let mut node_name_to_id: HashMap<String, SourceTableId> = HashMap::new();
    let mut sources = Vec::new();

    for node in &registration.node_sources {
        let source_id = next_id(conn)?;
        insert_source_row(
            conn,
            source_id,
            graph_id,
            SourceKind::Node,
            &node.name,
            &node.table,
            &node.identity_column,
        )?;
        let sid = source_id_from_i64(source_id)?;
        node_name_to_id.insert(node.name.to_ascii_lowercase(), sid);
        sources.push(RegisteredSource {
            id: sid,
            kind: SourceKind::Node,
            name: node.name.clone(),
            table_name: node.table.clone(),
            id_col: node.identity_column.clone(),
            roles: Vec::new(),
        });
    }

    for rel in &registration.relationship_sources {
        let source_id = next_id(conn)?;
        insert_source_row(
            conn,
            source_id,
            graph_id,
            SourceKind::Relationship,
            &rel.name,
            &rel.table,
            &rel.identity_column,
        )?;
        let mut roles = Vec::with_capacity(rel.roles.len());
        for (ordinal, role) in rel.roles.iter().enumerate() {
            let role_id = next_id(conn)?;
            let target_source_id = match &role.target_node_source {
                Some(target_name) => {
                    let target = node_name_to_id
                        .get(&target_name.to_ascii_lowercase())
                        .copied()
                        .ok_or_else(|| {
                            Error::catalog(format!(
                                "role `{}` references unknown node source `{target_name}`",
                                role.name
                            ))
                        })?;
                    Some(target)
                }
                None => None,
            };
            insert_role_row(conn, role_id, source_id, ordinal, role, target_source_id)?;
            roles.push(RegisteredRole {
                id: role_id_from_i64(role_id)?,
                ordinal,
                name: role.name.clone(),
                col_name: role.column.clone(),
                target_source_id,
                discriminator_col: role.discriminator_column.clone(),
                cardinality: role.cardinality,
            });
        }
        sources.push(RegisteredSource {
            id: source_id_from_i64(source_id)?,
            kind: SourceKind::Relationship,
            name: rel.name.clone(),
            table_name: rel.table.clone(),
            id_col: rel.identity_column.clone(),
            roles,
        });
    }

    Ok(RegisteredGraph {
        id: graph_id_from_i64(graph_id)?,
        name: registration.name.clone(),
        generation: 1,
        owned,
        sources,
        extensions: Vec::new(),
    })
}

fn validate_tables_exist(conn: &Connection, registration: &GraphRegistration) -> Result<()> {
    conn.with_schema(MAIN_DB_ID, |schema| {
        for node in &registration.node_sources {
            if schema
                .get_btree_table(NamespaceId::ROOT, &node.table)
                .is_none()
            {
                return Err(Error::catalog(format!(
                    "node source table `{}` does not exist",
                    node.table
                )));
            }
        }
        for rel in &registration.relationship_sources {
            if schema
                .get_btree_table(NamespaceId::ROOT, &rel.table)
                .is_none()
            {
                return Err(Error::catalog(format!(
                    "relationship source table `{}` does not exist",
                    rel.table
                )));
            }
        }
        Ok(())
    })
}

fn insert_source_row(
    conn: &Arc<Connection>,
    id: i64,
    graph_id: i64,
    kind: SourceKind,
    name: &str,
    table_name: &str,
    id_col: &str,
) -> Result<()> {
    let mut stmt = conn.prepare_internal(format!(
        "INSERT INTO {SOURCES_TABLE} (id, graph_id, kind, name, table_name, id_col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
    ))?;
    stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))?;
    stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(graph_id))?;
    stmt.bind_at(
        NonZeroUsize::new(3).expect("3"),
        Value::build_text(kind.as_str().to_owned()),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(4).expect("4"),
        Value::build_text(name.to_owned()),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(5).expect("5"),
        Value::build_text(table_name.to_owned()),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(6).expect("6"),
        Value::build_text(id_col.to_owned()),
    )?;
    stmt.run_ignore_rows()?;
    Ok(())
}

fn insert_role_row(
    conn: &Arc<Connection>,
    id: i64,
    source_id: i64,
    ordinal: usize,
    role: &RoleSourceRegistration,
    target_source_id: Option<SourceTableId>,
) -> Result<()> {
    let mut stmt = conn.prepare_internal(format!(
        "INSERT INTO {ROLES_TABLE} \
         (id, source_id, ordinal, name, col_name, target_source_id, discriminator_col, cardinality) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    ))?;
    stmt.bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))?;
    stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(source_id))?;
    stmt.bind_at(
        NonZeroUsize::new(3).expect("3"),
        Value::from_i64(ordinal as i64),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(4).expect("4"),
        Value::build_text(role.name.clone()),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(5).expect("5"),
        role.column
            .as_ref()
            .map_or(Value::Null, |c| Value::build_text(c.clone())),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(6).expect("6"),
        target_source_id.map_or(Value::Null, |t| Value::from_i64(t.get() as i64)),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(7).expect("7"),
        role.discriminator_column
            .as_ref()
            .map_or(Value::Null, |c| Value::build_text(c.clone())),
    )?;
    stmt.bind_at(
        NonZeroUsize::new(8).expect("8"),
        Value::build_text(cardinality_str(role.cardinality).to_owned()),
    )?;
    stmt.run_ignore_rows()?;
    Ok(())
}

pub(crate) fn next_id(conn: &Arc<Connection>) -> Result<i64> {
    let mut stmt = conn.prepare_internal(format!("SELECT nextval('{SEQ_NAME}')"))?;
    let rows = stmt.run_collect_rows()?;
    let Some(first_row) = rows.first() else {
        return Err(Error::catalog("graph sequence returned no value"));
    };
    row_i64(first_row, 0)
}

fn infer_identity_column(table: &turso_core::schema::BTreeTable) -> String {
    if let Some((pk_col, _)) = table.primary_key_columns.first() {
        return pk_col.clone();
    }
    if table.has_rowid {
        "rowid".to_owned()
    } else {
        table
            .columns()
            .first()
            .and_then(|c| c.name.clone())
            .unwrap_or_else(|| "rowid".to_owned())
    }
}

fn graph_id_from_i64(id: i64) -> Result<GraphId> {
    let raw = u64::try_from(id).map_err(|_| Error::catalog(format!("invalid graph id {id}")))?;
    GraphId::new(raw).map_err(|_| Error::catalog(format!("invalid graph id {id}")))
}

fn source_id_from_i64(id: i64) -> Result<SourceTableId> {
    let raw = u64::try_from(id).map_err(|_| Error::catalog(format!("invalid source id {id}")))?;
    SourceTableId::new(raw).map_err(|_| Error::catalog(format!("invalid source id {id}")))
}

fn role_id_from_i64(id: i64) -> Result<RoleId> {
    let raw = u32::try_from(id).map_err(|_| Error::catalog(format!("invalid role id {id}")))?;
    RoleId::new(raw).map_err(|_| Error::catalog(format!("invalid role id {id}")))
}

pub(crate) fn reload_dialect_schema(conn: &Arc<Connection>) -> Result<()> {
    let mut state = ReparseSchemaState::default();
    let pager = conn.get_pager();
    loop {
        match conn.reparse_schema_nonblock(&mut state)? {
            IOResult::Done(()) => return Ok(()),
            IOResult::IO(completions) => completions.wait(pager.io.as_ref())?,
        }
    }
}

pub(crate) fn with_write_tx<T>(conn: &Arc<Connection>, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if conn.get_auto_commit() {
        let mut begin = conn.prepare_engine_schema_statement("BEGIN IMMEDIATE")?;
        begin.run_ignore_rows()?;
        match f() {
            Ok(value) => {
                let mut commit = conn.prepare_engine_schema_statement("COMMIT")?;
                commit.run_ignore_rows()?;
                Ok(value)
            }
            Err(err) => {
                if let Ok(mut rb) = conn.prepare_engine_schema_statement("ROLLBACK") {
                    let _ = rb.run_ignore_rows();
                }
                Err(err)
            }
        }
    } else {
        let mut sp = conn.prepare_engine_schema_statement("SAVEPOINT __turso_internal_g_sp")?;
        sp.run_ignore_rows()?;
        match f() {
            Ok(value) => {
                let mut rel = conn
                    .prepare_engine_schema_statement("RELEASE SAVEPOINT __turso_internal_g_sp")?;
                rel.run_ignore_rows()?;
                Ok(value)
            }
            Err(err) => {
                if let Ok(mut rb) = conn
                    .prepare_engine_schema_statement("ROLLBACK TO SAVEPOINT __turso_internal_g_sp")
                {
                    let _ = rb.run_ignore_rows();
                }
                if let Ok(mut rel) =
                    conn.prepare_engine_schema_statement("RELEASE SAVEPOINT __turso_internal_g_sp")
                {
                    let _ = rel.run_ignore_rows();
                }
                Err(err)
            }
        }
    }
}

fn row_i64(row: &[Value], idx: usize) -> Result<i64> {
    match row.get(idx) {
        Some(Value::Numeric(turso_core::Numeric::Integer(v))) => Ok(*v),
        other => Err(Error::catalog(format!(
            "expected integer at column {idx}, got {other:?}"
        ))),
    }
}

fn row_opt_i64(row: &[Value], idx: usize) -> Result<Option<i64>> {
    match row.get(idx) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Numeric(turso_core::Numeric::Integer(v))) => Ok(Some(*v)),
        other => Err(Error::catalog(format!(
            "expected nullable integer at column {idx}, got {other:?}"
        ))),
    }
}

fn row_text(row: &[Value], idx: usize) -> Result<String> {
    match row.get(idx) {
        Some(Value::Text(text)) => Ok(text.as_str().to_owned()),
        other => Err(Error::catalog(format!(
            "expected text at column {idx}, got {other:?}"
        ))),
    }
}

fn row_opt_text(row: &[Value], idx: usize) -> Result<Option<String>> {
    match row.get(idx) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Text(text)) => Ok(Some(text.as_str().to_owned())),
        other => Err(Error::catalog(format!(
            "expected nullable text at column {idx}, got {other:?}"
        ))),
    }
}

fn row_blob(row: &[Value], idx: usize) -> Result<Vec<u8>> {
    match row.get(idx) {
        Some(Value::Blob(bytes)) => Ok(bytes.to_vec()),
        Some(Value::Text(text)) => Ok(text.as_str().as_bytes().to_vec()),
        other => Err(Error::catalog(format!(
            "expected blob at column {idx}, got {other:?}"
        ))),
    }
}

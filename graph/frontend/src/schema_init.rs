//! Internal tables that the graph frontend creates in a database.
//!
//! Mirrors `postgres/frontend/schema_init.rs`: each table has a declarative
//! `TableInit`, and `open` runs missing statements in one transaction via
//! `Connection::prepare_engine_schema_statement`. Every object uses the
//! `__turso_internal_g_` prefix, which `turso_core` already protects from user
//! DDL, user DML, `ANALYZE`, and MVCC portable logical logs.

use turso_core::namespace::NamespaceId;
use turso_core::schema::Schema;
use turso_core::Result;

pub(crate) const INTERNAL_PREFIX: &str = "__turso_internal_g_";
pub(crate) const SEQ_NAME: &str = "__turso_internal_g_seq";
pub(crate) const SEQ_BACKING_TABLE: &str = "__turso_internal_seq___turso_internal_g_seq";
pub(crate) const GRAPHS_TABLE: &str = "__turso_internal_g_graphs";
pub(crate) const SOURCES_TABLE: &str = "__turso_internal_g_sources";
pub(crate) const ROLES_TABLE: &str = "__turso_internal_g_roles";
pub(crate) const EXT_TABLE: &str = "__turso_internal_g_ext";

/// The DDL statements that create `table` when the database lacks it.
pub(crate) struct TableInit {
    pub(crate) table: &'static str,
    pub(crate) statements: &'static [&'static str],
}

const SEQ_INIT: TableInit = TableInit {
    table: SEQ_BACKING_TABLE,
    statements: &["CREATE SEQUENCE __turso_internal_g_seq START WITH 1"],
};

const GRAPHS_INIT: TableInit = TableInit {
    table: GRAPHS_TABLE,
    statements: &["CREATE TABLE __turso_internal_g_graphs (\
            id INTEGER PRIMARY KEY, \
            name TEXT NOT NULL UNIQUE COLLATE NOCASE, \
            generation INTEGER NOT NULL DEFAULT 1, \
            owned INTEGER NOT NULL DEFAULT 1\
        )"],
};

const SOURCES_INIT: TableInit = TableInit {
    table: SOURCES_TABLE,
    statements: &[
        "CREATE TABLE __turso_internal_g_sources (\
            id INTEGER PRIMARY KEY, \
            graph_id INTEGER NOT NULL, \
            kind TEXT NOT NULL, \
            name TEXT NOT NULL, \
            table_name TEXT NOT NULL, \
            id_col TEXT NOT NULL, \
            UNIQUE (graph_id, kind, name)\
        )",
        "CREATE INDEX __turso_internal_g_sources_graph \
         ON __turso_internal_g_sources (graph_id, id)",
    ],
};

const ROLES_INIT: TableInit = TableInit {
    table: ROLES_TABLE,
    statements: &[
        "CREATE TABLE __turso_internal_g_roles (\
            id INTEGER PRIMARY KEY, \
            source_id INTEGER NOT NULL, \
            ordinal INTEGER NOT NULL, \
            name TEXT NOT NULL, \
            col_name TEXT, \
            target_source_id INTEGER, \
            discriminator_col TEXT, \
            cardinality TEXT NOT NULL, \
            UNIQUE (source_id, name)\
        )",
        "CREATE INDEX __turso_internal_g_roles_source \
         ON __turso_internal_g_roles (source_id, ordinal)",
    ],
};

const EXT_INIT: TableInit = TableInit {
    table: EXT_TABLE,
    statements: &["CREATE TABLE __turso_internal_g_ext (\
            graph_id INTEGER NOT NULL, \
            kind TEXT NOT NULL, \
            name TEXT NOT NULL, \
            body BLOB NOT NULL, \
            PRIMARY KEY (graph_id, kind, name)\
        )"],
};

/// Every global catalog object of the graph frontend, in creation order.
static TABLE_INITS: [TableInit; 5] = [SEQ_INIT, GRAPHS_INIT, SOURCES_INIT, ROLES_INIT, EXT_INIT];

/// Returns the DDL statements that create catalog objects missing from `schema`.
/// Read-only databases receive no statements.
pub(crate) fn initialize_statements(
    schema: &Schema,
    read_only: bool,
) -> Result<std::vec::IntoIter<String>> {
    if read_only {
        return Ok(Vec::new().into_iter());
    }
    let statements = TABLE_INITS
        .iter()
        .filter(|init| !has_catalog_object(schema, init.table))
        .flat_map(|init| init.statements.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    Ok(statements.into_iter())
}

/// Returns the per-graph owned storage DDL statements for graph `graph_id`.
pub(crate) fn owned_graph_storage_statements(
    graph_id: i64,
    include_many_roles: bool,
) -> Vec<String> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let edges = owned_edges_table(graph_id);
    let mut statements = vec![
        format!(
            "CREATE TABLE {nodes} (\
                id INTEGER PRIMARY KEY, \
                labels BLOB NOT NULL, \
                props BLOB NOT NULL\
            )"
        ),
        format!(
            "CREATE TABLE {labels} (\
                label TEXT NOT NULL, \
                nid INTEGER NOT NULL, \
                PRIMARY KEY (label, nid)\
            )"
        ),
        format!(
            "CREATE TABLE {edges} (\
                id INTEGER PRIMARY KEY, \
                type TEXT NOT NULL, \
                src INTEGER NOT NULL, \
                dst INTEGER NOT NULL, \
                props BLOB NOT NULL, \
                mkey BLOB\
            )"
        ),
        format!("CREATE INDEX {INTERNAL_PREFIX}eo{graph_id} ON {edges} (src, type, dst)"),
        format!("CREATE INDEX {INTERNAL_PREFIX}ei{graph_id} ON {edges} (dst, type, src)"),
        format!("CREATE INDEX {INTERNAL_PREFIX}et{graph_id} ON {edges} (type, src, dst)"),
        format!(
            "CREATE UNIQUE INDEX {INTERNAL_PREFIX}em{graph_id} \
             ON {edges} (mkey) WHERE mkey IS NOT NULL"
        ),
    ];
    if include_many_roles {
        let roles = owned_roles_table(graph_id);
        statements.push(format!(
            "CREATE TABLE {roles} (\
                eid INTEGER NOT NULL, \
                role TEXT NOT NULL, \
                nid INTEGER NOT NULL, \
                PRIMARY KEY (eid, role, nid)\
            )"
        ));
        statements.push(format!(
            "CREATE INDEX {INTERNAL_PREFIX}ri{graph_id} ON {roles} (role, nid, eid)"
        ));
    }
    statements
}

pub(crate) fn owned_nodes_table(graph_id: i64) -> String {
    format!("{INTERNAL_PREFIX}n{graph_id}")
}

pub(crate) fn owned_labels_table(graph_id: i64) -> String {
    format!("{INTERNAL_PREFIX}l{graph_id}")
}

pub(crate) fn owned_edges_table(graph_id: i64) -> String {
    format!("{INTERNAL_PREFIX}e{graph_id}")
}

pub(crate) fn owned_roles_table(graph_id: i64) -> String {
    format!("{INTERNAL_PREFIX}r{graph_id}")
}

fn has_catalog_object(schema: &Schema, table_name: &str) -> bool {
    if table_name == SEQ_BACKING_TABLE {
        schema
            .sequences_by_name(NamespaceId::ROOT)
            .contains_key(SEQ_NAME)
            || schema
                .get_btree_table(NamespaceId::ROOT, table_name)
                .is_some()
    } else {
        schema
            .get_btree_table(NamespaceId::ROOT, table_name)
            .is_some()
    }
}

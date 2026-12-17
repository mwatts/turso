//! Catalog metadata tables and per-graph owned domain tables for the graph
//! frontend.
//!
//! ## Internal Catalog vs User Domain Tables
//!
//! Mirrors `postgres/frontend/schema_init.rs`: **only** global frontend catalog
//! metadata uses the `__turso_internal_g_` prefix (`__turso_internal_g_seq`,
//! `_graphs`, `_sources`, `_roles`, `_ext`). `turso_core` protects
//! `__turso_internal_*` objects from user DDL, user DML, `ANALYZE`, and MVCC
//! portable logical logs.
//!
//! Per-graph owned storage (`g_<graph>_nodes`, `g_<graph>_labels`,
//! `g_<graph>_edges`, optional `g_<graph>_roles`, and FTS companion tables
//! `g_<graph>_fts_<name>`) holds **user domain data** and therefore uses normal
//! user table names (no `__turso_internal_` prefix). This keeps user graph data
//! included in MVCC portable logical logs and `ANALYZE` statistics, directly
//! queryable and joinable from SQL, and compatible with user views, IVM, and
//! CDC across both `DialectHost` and `AttachHost`.
//!
//! ## Why Owned Graph Tables Do Not Use TursoDB Custom Types
//!
//! Owned graph tables intentionally use standard SQLite affinities (`INTEGER`,
//! `TEXT`, `BLOB` storing JSONB payloads) rather than `CREATE TYPE`, `STRUCT`,
//! `UNION`, `ARRAY`, `ENUM`, or `Dialect::schema_builder().builtin_type(...)`:
//!
//! 1. **Schemaless property bags:** OpenCypher/LPG nodes and relationships hold
//!    dynamic per-instance key-value maps; fixed-schema `STRUCT`/`UNION` types
//!    cannot represent arbitrary properties without DDL on every new key. JSONB
//!    (`BLOB`) is the native dynamic map format.
//! 2. **`AttachHost` and experimental-flag compatibility:** `CREATE TYPE`,
//!    `STRUCT`, `UNION`, and `ARRAY` require `experimental_custom_types_enabled`
//!    on the host `Database`, and `Dialect::schema_builder()` only runs at open
//!    time in `DialectHost`. Using custom-typed columns would break
//!    `GraphConnection::attach()` on standard SQLite-dialect connections and
//!    plain SQLite/TursoDB tooling.
//! 3. **IVM compatibility:** Compiled-VDBE incremental view maintenance refuses
//!    tables with custom-typed columns (`core/incremental/vdbe_maintenance`).
//! 4. **FTS v2 JSON indexing:** Turso FTS v2 `json_fields` requires a `TEXT`
//!    column and rejects both JSONB `BLOB` and custom-typed columns.
//! 5. **Future typed graph schemas:** When a future typed GQL/schema mode
//!    declares fixed property columns, `STRICT` + custom types (`DOMAIN`,
//!    `ENUM`, `ARRAY`, `STRUCT`, and `TypeOrdering`) can be layered on top
//!    without changing the schemaless LPG table format.

use turso_core::namespace::NamespaceId;
use turso_core::schema::Schema;
use turso_core::Result;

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

/// Sanitizes a graph name into the `g_<graph>` user-table prefix.
pub fn owned_graph_prefix(graph_name: &str) -> String {
    let mut slug = String::with_capacity(graph_name.len());
    let mut last_underscore = false;
    for ch in graph_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_underscore = false;
        } else if !last_underscore && !slug.is_empty() {
            slug.push('_');
            last_underscore = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        "g_graph".to_owned()
    } else {
        format!("g_{slug}")
    }
}

/// Picks a collision-free user-table prefix (`g_<graph>`, or `g_<graph>_<id>`
/// if any table with that prefix already exists in `schema`).
pub(crate) fn unique_owned_graph_prefix(
    schema: &Schema,
    graph_name: &str,
    graph_id: i64,
) -> String {
    let base = owned_graph_prefix(graph_name);
    let collides = [
        owned_nodes_table_for_prefix(&base),
        owned_labels_table_for_prefix(&base),
        owned_edges_table_for_prefix(&base),
        owned_roles_table_for_prefix(&base),
    ]
    .iter()
    .any(|tbl| schema.get_btree_table(NamespaceId::ROOT, tbl).is_some());
    if collides {
        format!("{base}_{graph_id}")
    } else {
        base
    }
}

/// Returns the per-graph owned domain storage DDL statements for `prefix`
/// (e.g., `g_social` -> `g_social_nodes`, `g_social_labels`, `g_social_edges`).
pub(crate) fn owned_graph_storage_statements(
    prefix: &str,
    include_many_roles: bool,
) -> Vec<String> {
    let nodes = owned_nodes_table_for_prefix(prefix);
    let labels = owned_labels_table_for_prefix(prefix);
    let edges = owned_edges_table_for_prefix(prefix);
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
        format!("CREATE INDEX {prefix}_edges_out ON {edges} (src, type, dst)"),
        format!("CREATE INDEX {prefix}_edges_in ON {edges} (dst, type, src)"),
        format!("CREATE INDEX {prefix}_edges_type ON {edges} (type, src, dst)"),
        format!(
            "CREATE UNIQUE INDEX {prefix}_edges_mkey \
             ON {edges} (mkey) WHERE mkey IS NOT NULL"
        ),
    ];
    if include_many_roles {
        let roles = owned_roles_table_for_prefix(prefix);
        statements.push(format!(
            "CREATE TABLE {roles} (\
                eid INTEGER NOT NULL, \
                role TEXT NOT NULL, \
                nid INTEGER NOT NULL, \
                PRIMARY KEY (eid, role, nid)\
            )"
        ));
        statements.push(format!(
            "CREATE INDEX {prefix}_roles_in ON {roles} (role, nid, eid)"
        ));
    }
    statements
}

pub(crate) fn owned_nodes_table_for_prefix(prefix: &str) -> String {
    format!("{prefix}_nodes")
}

pub(crate) fn owned_labels_table_for_prefix(prefix: &str) -> String {
    format!("{prefix}_labels")
}

pub(crate) fn owned_edges_table_for_prefix(prefix: &str) -> String {
    format!("{prefix}_edges")
}

pub(crate) fn owned_roles_table_for_prefix(prefix: &str) -> String {
    format!("{prefix}_roles")
}

pub fn owned_nodes_table(graph_name: &str) -> String {
    owned_nodes_table_for_prefix(&owned_graph_prefix(graph_name))
}

pub fn owned_labels_table(graph_name: &str) -> String {
    owned_labels_table_for_prefix(&owned_graph_prefix(graph_name))
}

pub fn owned_edges_table(graph_name: &str) -> String {
    owned_edges_table_for_prefix(&owned_graph_prefix(graph_name))
}

pub fn owned_roles_table(graph_name: &str) -> String {
    owned_roles_table_for_prefix(&owned_graph_prefix(graph_name))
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

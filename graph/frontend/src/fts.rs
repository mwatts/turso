//! Native Turso FTS v2 (`tantivy`) JSON-field and text indexing for both owned
//! and adopted graphs, with metadata persisted in `__turso_internal_g_ext`
//! (`kind = 'fts'`).

use std::num::NonZeroUsize;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use turso_core::{Connection, Numeric, Value};

use crate::catalog::{upsert_extension, with_write_tx};
use crate::error::{Error, Result};
use crate::schema_init::{owned_labels_table, owned_nodes_table, EXT_TABLE, INTERNAL_PREFIX};
use crate::schema_state::{RegisteredGraph, SourceKind};

pub(crate) const EXT_KIND_FTS: &str = "fts";

/// Configuration for creating a Turso FTS v2 index on a graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FtsIndexSpec {
    /// Logical index name within the graph.
    pub name: String,
    /// Optional label (for owned graphs) or node source name (for adopted
    /// graphs). When `None` on an owned graph, indexes all owned nodes.
    pub label: Option<String>,
    /// Columns to include in `USING fts(...)`. For owned graphs this defaults
    /// to `["props"]`.
    pub columns: Vec<String>,
    /// Subset of `columns` indexed as structured JSON objects (`json_fields`).
    pub json_fields: Vec<String>,
    /// Optional FTS text tokenizer (e.g. `default`, `raw`, `ru_stem`, `ngram`).
    pub tokenizer: Option<String>,
    /// Optional JSON-field tokenizer (e.g. `raw`, `default`, `ru_stem`, `ngram`).
    pub json_tokenizer: Option<String>,
}

/// Persisted FTS index metadata stored in `__turso_internal_g_ext`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredFtsIndex {
    pub spec: FtsIndexSpec,
    /// Physical SQLite index name.
    pub sql_index_name: String,
    /// Physical table holding the indexed columns (either the adopted table or
    /// an owned companion projection table `__turso_internal_g_f{gid}_{name}`).
    pub physical_table: String,
    /// Primary key / identity column on `physical_table`.
    pub id_col: String,
    /// True when `physical_table` is a managed companion table for an owned
    /// graph (since owned `props` is JSONB BLOB while FTS `json_fields` indexes
    /// JSON `TEXT`).
    pub managed_companion: bool,
}

/// One ranked full-text search hit returned by `search_fts`.
#[derive(Debug, Clone, PartialEq)]
pub struct FtsHit {
    pub id: i64,
    pub score: f64,
}

/// Creates a Turso FTS v2 index on `graph` and persists its descriptor in
/// `__turso_internal_g_ext`.
pub(crate) fn create_fts_index(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    mut spec: FtsIndexSpec,
) -> Result<RegisteredFtsIndex> {
    let safe_name = sanitize_ident(&spec.name);
    if safe_name.is_empty() {
        return Err(Error::catalog("FTS index name must not be empty"));
    }

    let graph_id = graph.id.get() as i64;
    let (physical_table, id_col, sql_index_name, managed_companion) = if graph.owned {
        if spec.columns.is_empty() {
            spec.columns = vec!["props".to_owned()];
        }
        if spec.json_fields.is_empty() && spec.columns.iter().any(|c| c == "props") {
            spec.json_fields = vec!["props".to_owned()];
        }
        let companion = format!("{INTERNAL_PREFIX}f{graph_id}_{safe_name}");
        let idx_name = format!("{INTERNAL_PREFIX}fi{graph_id}_{safe_name}");
        (companion, "id".to_owned(), idx_name, true)
    } else {
        let source = match &spec.label {
            Some(lbl) => graph.source_by_name(SourceKind::Node, lbl).ok_or_else(|| {
                Error::catalog(format!(
                    "node source `{lbl}` not found on graph `{}`",
                    graph.name
                ))
            })?,
            None => graph.node_sources().next().ok_or_else(|| {
                Error::catalog(format!("graph `{}` has no node sources", graph.name))
            })?,
        };
        if spec.columns.is_empty() {
            return Err(Error::catalog(
                "FTS index on an adopted graph requires at least one column",
            ));
        }
        let idx_name = format!("idx_g{graph_id}_fts_{safe_name}");
        (
            source.table_name.clone(),
            source.id_col.clone(),
            idx_name,
            false,
        )
    };

    let registered = RegisteredFtsIndex {
        spec: spec.clone(),
        sql_index_name,
        physical_table: physical_table.clone(),
        id_col,
        managed_companion,
    };

    with_write_tx(conn, || {
        if managed_companion {
            let create_tbl = format!(
                "CREATE TABLE IF NOT EXISTS {physical_table} (\
                    id INTEGER PRIMARY KEY, \
                    props TEXT\
                )"
            );
            let mut s = conn.prepare_engine_schema_statement(&create_tbl)?;
            s.run_ignore_rows()?;
            populate_owned_companion(conn, graph_id, &registered)?;
        }

        let create_idx = build_create_fts_index_sql(&registered);
        let mut idx_stmt = conn.prepare_engine_schema_statement(&create_idx)?;
        idx_stmt.run_ignore_rows()?;
        Ok(())
    })?;

    let body = serde_json::to_vec(&registered)
        .map_err(|err| Error::catalog(format!("failed to serialize FTS metadata: {err}")))?;
    upsert_extension(conn, graph.id, EXT_KIND_FTS, &spec.name, &body)?;
    Ok(registered)
}

/// Drops a registered FTS v2 index (and its managed companion table if owned)
/// and removes its metadata from `__turso_internal_g_ext`.
pub(crate) fn drop_fts_index(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    index_name: &str,
) -> Result<bool> {
    let Some(reg) = find_fts_index(graph, index_name)? else {
        return Ok(false);
    };
    with_write_tx(conn, || {
        let mut drop_idx = conn.prepare_engine_schema_statement(&format!(
            "DROP INDEX IF EXISTS {}",
            quote_ident(&reg.sql_index_name)
        ))?;
        drop_idx.run_ignore_rows()?;
        if reg.managed_companion {
            let mut drop_tbl = conn.prepare_engine_schema_statement(&format!(
                "DROP TABLE IF EXISTS {}",
                quote_ident(&reg.physical_table)
            ))?;
            drop_tbl.run_ignore_rows()?;
        }
        let mut del = conn.prepare_internal(format!(
            "DELETE FROM {EXT_TABLE} WHERE graph_id = ?1 AND kind = ?2 AND name = ?3"
        ))?;
        del.bind_at(
            NonZeroUsize::new(1).expect("1"),
            Value::from_i64(graph.id.get() as i64),
        )?;
        del.bind_at(
            NonZeroUsize::new(2).expect("2"),
            Value::build_text(EXT_KIND_FTS),
        )?;
        del.bind_at(
            NonZeroUsize::new(3).expect("3"),
            Value::build_text(index_name.to_owned()),
        )?;
        del.run_ignore_rows()?;
        Ok(())
    })?;
    Ok(true)
}

/// Runs a ranked full-text search against a registered FTS v2 index using
/// `fts_match(...)` and `fts_score(...)`.
pub(crate) fn search_fts(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    index_name: &str,
    query: &str,
    limit: Option<i64>,
) -> Result<Vec<FtsHit>> {
    let reg = find_fts_index(graph, index_name)?.ok_or_else(|| {
        Error::catalog(format!(
            "FTS index `{index_name}` is not registered on graph `{}`",
            graph.name
        ))
    })?;
    let cols_sql = reg
        .spec
        .columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let limit_clause = if limit.is_some() { " LIMIT ?2" } else { "" };
    let sql = format!(
        "SELECT {id_col}, fts_score({cols_sql}, ?1) AS score \
         FROM {tbl} \
         WHERE fts_match({cols_sql}, ?1) \
         ORDER BY score DESC{limit_clause}",
        id_col = quote_ident(&reg.id_col),
        tbl = quote_ident(&reg.physical_table),
    );
    let mut stmt = conn.prepare_internal(sql)?;
    stmt.bind_at(
        NonZeroUsize::new(1).expect("1"),
        Value::build_text(query.to_owned()),
    )?;
    if let Some(lim) = limit {
        stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(lim))?;
    }
    let rows = stmt.run_collect_rows()?;
    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(Value::Numeric(Numeric::Integer(id))) = row.first() else {
            continue;
        };
        let score = match row.get(1) {
            Some(Value::Numeric(Numeric::Float(f))) => f64::from(*f),
            Some(Value::Numeric(Numeric::Integer(i))) => *i as f64,
            _ => 0.0,
        };
        hits.push(FtsHit { id: *id, score });
    }
    Ok(hits)
}

/// Refreshes any managed FTS companion tables on an owned graph after a
/// mutation (no-op when the graph has no registered FTS indexes).
pub(crate) fn sync_owned_fts_indexes(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
) -> Result<()> {
    if !graph.owned {
        return Ok(());
    }
    let indexes = list_fts_indexes(graph)?;
    if indexes.is_empty() {
        return Ok(());
    }
    let graph_id = graph.id.get() as i64;
    for reg in indexes {
        if reg.managed_companion {
            populate_owned_companion(conn, graph_id, &reg)?;
        }
    }
    Ok(())
}

/// Lists all FTS indexes registered on `graph`.
pub(crate) fn list_fts_indexes(graph: &RegisteredGraph) -> Result<Vec<RegisteredFtsIndex>> {
    let mut out = Vec::new();
    for ext in &graph.extensions {
        if ext.kind == EXT_KIND_FTS {
            let parsed: RegisteredFtsIndex = serde_json::from_slice(&ext.body).map_err(|err| {
                Error::catalog(format!(
                    "corrupt FTS extension metadata `{}`: {err}",
                    ext.name
                ))
            })?;
            out.push(parsed);
        }
    }
    Ok(out)
}

fn find_fts_index(graph: &RegisteredGraph, index_name: &str) -> Result<Option<RegisteredFtsIndex>> {
    for reg in list_fts_indexes(graph)? {
        if reg.spec.name.eq_ignore_ascii_case(index_name) {
            return Ok(Some(reg));
        }
    }
    Ok(None)
}

fn populate_owned_companion(
    conn: &Arc<Connection>,
    graph_id: i64,
    reg: &RegisteredFtsIndex,
) -> Result<()> {
    let nodes = owned_nodes_table(graph_id);
    let labels = owned_labels_table(graph_id);
    let companion = &reg.physical_table;

    let mut del = conn.prepare_internal(format!("DELETE FROM {companion}"))?;
    del.run_ignore_rows()?;

    match &reg.spec.label {
        Some(lbl) => {
            let mut ins = conn.prepare_internal(format!(
                "INSERT INTO {companion} (id, props) \
                 SELECT n.id, json(n.props) FROM {nodes} AS n \
                 INNER JOIN {labels} AS l ON l.nid = n.id \
                 WHERE l.label = ?1"
            ))?;
            ins.bind_at(
                NonZeroUsize::new(1).expect("1"),
                Value::build_text(lbl.clone()),
            )?;
            ins.run_ignore_rows()?;
        }
        None => {
            let mut ins = conn.prepare_internal(format!(
                "INSERT INTO {companion} (id, props) \
                 SELECT id, json(props) FROM {nodes}"
            ))?;
            ins.run_ignore_rows()?;
        }
    }
    Ok(())
}

fn build_create_fts_index_sql(reg: &RegisteredFtsIndex) -> String {
    let cols = reg
        .spec
        .columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let mut opts = Vec::new();
    if !reg.spec.json_fields.is_empty() {
        let fields = reg.spec.json_fields.join(",");
        opts.push(format!("json_fields='{}'", escape_single_quotes(&fields)));
    }
    if let Some(tok) = &reg.spec.tokenizer {
        opts.push(format!("tokenizer='{}'", escape_single_quotes(tok)));
    }
    if let Some(jtok) = &reg.spec.json_tokenizer {
        opts.push(format!("json_tokenizer='{}'", escape_single_quotes(jtok)));
    }
    let with_clause = if opts.is_empty() {
        String::new()
    } else {
        format!(" WITH ({})", opts.join(", "))
    };
    format!(
        "CREATE INDEX {} ON {} USING fts({}){}",
        quote_ident(&reg.sql_index_name),
        quote_ident(&reg.physical_table),
        cols,
        with_clause,
    )
}

fn sanitize_ident(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn escape_single_quotes(text: &str) -> String {
    text.replace('\'', "''")
}

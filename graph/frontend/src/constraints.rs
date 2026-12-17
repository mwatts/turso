//! SQL-backed graph constraints and semantic ontology overlays persisted in
//! `__turso_internal_g_ext` (`kind = 'constraint'` and `kind = 'semantic'`).
//!
//! Property uniqueness compiles directly into SQL `CREATE UNIQUE INDEX`
//! (partial expression indexes on owned `__turso_internal_g_n{id}`, or native
//! column unique indexes on adopted node tables), while required/value checks
//! and role-cardinality bounds run atomically inside `with_write_tx`.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use turso_core::namespace::NamespaceId;
use turso_core::{Connection, Numeric, Value};

use crate::catalog::{upsert_extension, with_write_tx};
use crate::error::{Error, Result, STATUS_CONSTRAINT_VIOLATION};
use crate::schema_init::{
    owned_edges_table, owned_labels_table, owned_nodes_table, owned_roles_table, EXT_TABLE,
    INTERNAL_PREFIX,
};
use crate::schema_state::{RegisteredGraph, SourceKind};

pub(crate) const EXT_KIND_CONSTRAINT: &str = "constraint";
pub(crate) const EXT_KIND_SEMANTIC: &str = "semantic";
const SEMANTIC_OVERLAY_NAME: &str = "overlay";

/// Declarative constraint registered on a graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphConstraint {
    /// Uniqueness of one or more properties on nodes carrying `label` (or all
    /// nodes when `label` is `None`). Backed by a SQL `CREATE UNIQUE INDEX`.
    NodePropertyUnique {
        name: String,
        label: Option<String>,
        properties: Vec<String>,
    },
    /// Required (non-null) property on every node carrying `label`.
    NodePropertyRequired {
        name: String,
        label: String,
        property: String,
    },
    /// Domain / value predicate on `property` for every node carrying `label`.
    /// `sql_predicate` uses `val` as the extracted property expression (for
    /// example `"val >= 0 AND val <= 150"`).
    NodePropertyValue {
        name: String,
        label: String,
        property: String,
        sql_predicate: String,
    },
    /// Role participation cardinality on an owned n-ary relationship type.
    RoleCardinality {
        name: String,
        relation_type: String,
        role_name: String,
        min: u32,
        max: Option<u32>,
    },
}

impl GraphConstraint {
    pub fn name(&self) -> &str {
        match self {
            Self::NodePropertyUnique { name, .. }
            | Self::NodePropertyRequired { name, .. }
            | Self::NodePropertyValue { name, .. }
            | Self::RoleCardinality { name, .. } => name,
        }
    }
}

/// Persisted constraint record stored in `__turso_internal_g_ext`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredConstraint {
    pub constraint: GraphConstraint,
    /// Physical SQL `UNIQUE INDEX` name when compiled into SQLite B-tree DDL.
    pub sql_index_name: Option<String>,
}

/// Lightweight semantic ontology overlay (label inheritance & property typing)
/// persisted in `__turso_internal_g_ext` (`kind = 'semantic'`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticOverlay {
    /// Maps a child label to its direct parent labels (`subtype -> supertypes`).
    pub label_supertypes: HashMap<String, Vec<String>>,
    /// Maps `(label, property)` to a declared logical type name (e.g. `"INTEGER"`, `"TEXT"`).
    pub property_types: HashMap<String, HashMap<String, String>>,
}

impl SemanticOverlay {
    /// Returns `label` together with all transitive subtype labels that imply it.
    pub fn expand_subtypes(&self, label: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut queue = vec![label.to_owned()];
        while let Some(current) = queue.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            for (child, parents) in &self.label_supertypes {
                if parents.iter().any(|p| p == &current) && !seen.contains(child) {
                    queue.push(child.clone());
                }
            }
        }
        let mut out = seen.into_iter().collect::<Vec<_>>();
        out.sort();
        out
    }
}

/// Registers a constraint on `graph`, compiling unique constraints into native
/// SQL `CREATE UNIQUE INDEX` DDL, validating existing rows, and persisting the
/// constraint in `__turso_internal_g_ext`.
pub(crate) fn add_constraint(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    constraint: GraphConstraint,
) -> Result<RegisteredConstraint> {
    let safe_name = sanitize_ident(constraint.name());
    if safe_name.is_empty() {
        return Err(Error::catalog("constraint name must not be empty"));
    }
    let graph_id = graph.id.get() as i64;
    let mut sql_index_name = None;

    with_write_tx(conn, || {
        match &constraint {
            GraphConstraint::NodePropertyUnique {
                label, properties, ..
            } => {
                if properties.is_empty() {
                    return Err(Error::catalog(
                        "unique constraint requires at least one property",
                    ));
                }
                let (idx_name, ddl) = build_unique_index_sql(
                    graph,
                    graph_id,
                    &safe_name,
                    label.as_deref(),
                    properties,
                )?;
                let mut stmt = conn.prepare_engine_schema_statement(&ddl)?;
                stmt.run_ignore_rows()?;
                sql_index_name = Some(idx_name);
            }
            GraphConstraint::NodePropertyRequired { .. }
            | GraphConstraint::NodePropertyValue { .. }
            | GraphConstraint::RoleCardinality { .. } => {
                check_single_constraint(conn, graph, &constraint)?;
            }
        }
        Ok(())
    })?;

    let registered = RegisteredConstraint {
        constraint: constraint.clone(),
        sql_index_name,
    };
    let body = serde_json::to_vec(&registered)
        .map_err(|err| Error::catalog(format!("failed to serialize constraint: {err}")))?;
    upsert_extension(
        conn,
        graph.id,
        EXT_KIND_CONSTRAINT,
        constraint.name(),
        &body,
    )?;
    Ok(registered)
}

/// Drops a registered constraint and any backing SQL unique index.
pub(crate) fn drop_constraint(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    name: &str,
) -> Result<bool> {
    let all = list_constraints(graph)?;
    let Some(target) = all
        .into_iter()
        .find(|c| c.constraint.name().eq_ignore_ascii_case(name))
    else {
        return Ok(false);
    };
    with_write_tx(conn, || {
        if let Some(idx) = &target.sql_index_name {
            let mut drop_idx = conn.prepare_engine_schema_statement(&format!(
                "DROP INDEX IF EXISTS {}",
                quote_ident(idx)
            ))?;
            drop_idx.run_ignore_rows()?;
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
            Value::build_text(EXT_KIND_CONSTRAINT),
        )?;
        del.bind_at(
            NonZeroUsize::new(3).expect("3"),
            Value::build_text(name.to_owned()),
        )?;
        del.run_ignore_rows()?;
        Ok(())
    })?;
    Ok(true)
}

/// Lists all constraints registered on `graph`.
pub(crate) fn list_constraints(graph: &RegisteredGraph) -> Result<Vec<RegisteredConstraint>> {
    let mut out = Vec::new();
    for ext in &graph.extensions {
        if ext.kind == EXT_KIND_CONSTRAINT {
            let parsed: RegisteredConstraint =
                serde_json::from_slice(&ext.body).map_err(|err| {
                    Error::catalog(format!("corrupt constraint metadata `{}`: {err}", ext.name))
                })?;
            out.push(parsed);
        }
    }
    Ok(out)
}

/// Persists `SemanticOverlay` in `__turso_internal_g_ext` (`kind = 'semantic'`).
pub(crate) fn set_semantic_overlay(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    overlay: &SemanticOverlay,
) -> Result<()> {
    let body = serde_json::to_vec(overlay)
        .map_err(|err| Error::catalog(format!("failed to serialize semantic overlay: {err}")))?;
    upsert_extension(
        conn,
        graph.id,
        EXT_KIND_SEMANTIC,
        SEMANTIC_OVERLAY_NAME,
        &body,
    )
}

/// Reads the persisted `SemanticOverlay` for `graph`, if present.
pub(crate) fn get_semantic_overlay(graph: &RegisteredGraph) -> Result<Option<SemanticOverlay>> {
    for ext in &graph.extensions {
        if ext.kind == EXT_KIND_SEMANTIC && ext.name == SEMANTIC_OVERLAY_NAME {
            let parsed: SemanticOverlay = serde_json::from_slice(&ext.body).map_err(|err| {
                Error::catalog(format!("corrupt semantic overlay metadata: {err}"))
            })?;
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

/// Enforces all non-index constraints registered on `graph` inside the active
/// write transaction (rolling back automatically if any check fails).
///
/// `NodePropertyUnique` constraints are already enforced synchronously by their
/// SQL `UNIQUE INDEX` during `INSERT`/`UPDATE` — this function checks required
/// properties, domain value predicates, and role cardinalities.
pub(crate) fn enforce_owned_constraints(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
) -> Result<()> {
    let constraints = list_constraints(graph)?;
    for reg in &constraints {
        if matches!(reg.constraint, GraphConstraint::NodePropertyUnique { .. }) {
            // Enforced natively by SQL CREATE UNIQUE INDEX.
            continue;
        }
        check_single_constraint(conn, graph, &reg.constraint)?;
    }
    Ok(())
}

fn check_single_constraint(
    conn: &Arc<Connection>,
    graph: &RegisteredGraph,
    constraint: &GraphConstraint,
) -> Result<()> {
    let graph_id = graph.id.get() as i64;
    match constraint {
        GraphConstraint::NodePropertyUnique { .. } => Ok(()),
        GraphConstraint::NodePropertyRequired {
            name,
            label,
            property,
        } => {
            if graph.owned {
                let nodes = owned_nodes_table(graph_id);
                let labels = owned_labels_table(graph_id);
                let path = json_path(property);
                let mut stmt = conn.prepare_internal(format!(
                    "SELECT n.id FROM {nodes} AS n \
                     INNER JOIN {labels} AS l ON l.nid = n.id \
                     WHERE l.label = ?1 AND jsonb_extract(n.props, ?2) IS NULL \
                     LIMIT 1"
                ))?;
                stmt.bind_at(
                    NonZeroUsize::new(1).expect("1"),
                    Value::build_text(label.clone()),
                )?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::build_text(path))?;
                if let Some(row) = stmt.run_collect_rows()?.first() {
                    return Err(Error::cypher(
                        STATUS_CONSTRAINT_VIOLATION,
                        format!(
                            "constraint `{name}` violated: node {:?} with label `{label}` is missing required property `{property}`",
                            row.first()
                        ),
                    ));
                }
            } else if let Some(src) = graph.source_by_name(SourceKind::Node, label) {
                let mut stmt = conn.prepare_internal(format!(
                    "SELECT {} FROM {} WHERE {} IS NULL LIMIT 1",
                    quote_ident(&src.id_col),
                    quote_ident(&src.table_name),
                    quote_ident(property),
                ))?;
                if let Some(row) = stmt.run_collect_rows()?.first() {
                    return Err(Error::cypher(
                        STATUS_CONSTRAINT_VIOLATION,
                        format!(
                            "constraint `{name}` violated: row {:?} in `{}` is missing required property `{property}`",
                            row.first(),
                            src.table_name
                        ),
                    ));
                }
            }
            Ok(())
        }
        GraphConstraint::NodePropertyValue {
            name,
            label,
            property,
            sql_predicate,
        } => {
            if graph.owned {
                let nodes = owned_nodes_table(graph_id);
                let labels = owned_labels_table(graph_id);
                let path = json_path(property);
                let mut stmt = conn.prepare_internal(format!(
                    "SELECT id FROM (\
                        SELECT n.id AS id, jsonb_extract(n.props, ?2) AS val \
                        FROM {nodes} AS n \
                        INNER JOIN {labels} AS l ON l.nid = n.id \
                        WHERE l.label = ?1\
                     ) WHERE val IS NOT NULL AND NOT ({sql_predicate}) LIMIT 1"
                ))?;
                stmt.bind_at(
                    NonZeroUsize::new(1).expect("1"),
                    Value::build_text(label.clone()),
                )?;
                stmt.bind_at(NonZeroUsize::new(2).expect("2"), Value::build_text(path))?;
                if let Some(row) = stmt.run_collect_rows()?.first() {
                    return Err(Error::cypher(
                        STATUS_CONSTRAINT_VIOLATION,
                        format!(
                            "constraint `{name}` violated: node {:?} with label `{label}` failed value check on `{property}`",
                            row.first()
                        ),
                    ));
                }
            } else if let Some(src) = graph.source_by_name(SourceKind::Node, label) {
                let mut stmt = conn.prepare_internal(format!(
                    "SELECT id FROM (\
                        SELECT {id_col} AS id, {prop_col} AS val FROM {tbl}\
                     ) WHERE val IS NOT NULL AND NOT ({sql_predicate}) LIMIT 1",
                    id_col = quote_ident(&src.id_col),
                    prop_col = quote_ident(property),
                    tbl = quote_ident(&src.table_name),
                ))?;
                if let Some(row) = stmt.run_collect_rows()?.first() {
                    return Err(Error::cypher(
                        STATUS_CONSTRAINT_VIOLATION,
                        format!(
                            "constraint `{name}` violated: row {:?} in `{}` failed value check on `{property}`",
                            row.first(),
                            src.table_name
                        ),
                    ));
                }
            }
            Ok(())
        }
        GraphConstraint::RoleCardinality {
            name,
            relation_type,
            role_name,
            min,
            max,
        } => {
            if !graph.owned {
                return Ok(());
            }
            let edges = owned_edges_table(graph_id);
            let roles = owned_roles_table(graph_id);
            let has_roles_tbl = conn
                .current_schema()
                .get_btree_table(NamespaceId::ROOT, &roles)
                .is_some();
            if !has_roles_tbl {
                return Ok(());
            }
            let mut stmt = conn.prepare_internal(format!(
                "SELECT e.id, (\
                    SELECT count(*) FROM {roles} AS r WHERE r.eid = e.id AND r.role = ?2\
                 ) AS cnt \
                 FROM {edges} AS e WHERE e.type = ?1"
            ))?;
            stmt.bind_at(
                NonZeroUsize::new(1).expect("1"),
                Value::build_text(relation_type.clone()),
            )?;
            stmt.bind_at(
                NonZeroUsize::new(2).expect("2"),
                Value::build_text(role_name.clone()),
            )?;
            for row in stmt.run_collect_rows()? {
                let Some(Value::Numeric(Numeric::Integer(eid))) = row.first() else {
                    continue;
                };
                let Some(Value::Numeric(Numeric::Integer(cnt))) = row.get(1) else {
                    continue;
                };
                let count = u32::try_from((*cnt).max(0)).unwrap_or(u32::MAX);
                if count < *min || max.is_some_and(|m| count > m) {
                    return Err(Error::cypher(
                        STATUS_CONSTRAINT_VIOLATION,
                        format!(
                            "constraint `{name}` violated: relation {eid} of type `{relation_type}` \
                             has {count} player(s) for role `{role_name}` (expected min={min}, max={max:?})"
                        ),
                    ));
                }
            }
            Ok(())
        }
    }
}

fn build_unique_index_sql(
    graph: &RegisteredGraph,
    graph_id: i64,
    safe_name: &str,
    label: Option<&str>,
    properties: &[String],
) -> Result<(String, String)> {
    if graph.owned {
        let nodes = owned_nodes_table(graph_id);
        let idx_name = format!("{INTERNAL_PREFIX}uc{graph_id}_{safe_name}");
        let exprs = properties
            .iter()
            .map(|p| {
                format!(
                    "jsonb_extract(props, '{}')",
                    escape_single_quotes(&json_path(p))
                )
            })
            .collect::<Vec<_>>();
        let mut where_parts = exprs
            .iter()
            .map(|e| format!("{e} IS NOT NULL"))
            .collect::<Vec<_>>();
        if let Some(lbl) = label {
            let quoted_lbl = escape_single_quotes(&serde_json::to_string(lbl).unwrap_or_default());
            where_parts.push(format!("instr(json(labels), '{quoted_lbl}') > 0"));
        }
        let ddl = format!(
            "CREATE UNIQUE INDEX {idx_name} ON {nodes} ({}) WHERE {}",
            exprs.join(", "),
            where_parts.join(" AND "),
        );
        Ok((idx_name, ddl))
    } else {
        let src = match label {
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
        let idx_name = format!("idx_g{graph_id}_uc_{safe_name}");
        let cols = properties
            .iter()
            .map(|p| quote_ident(p))
            .collect::<Vec<_>>();
        let where_parts = cols
            .iter()
            .map(|c| format!("{c} IS NOT NULL"))
            .collect::<Vec<_>>();
        let ddl = format!(
            "CREATE UNIQUE INDEX {} ON {} ({}) WHERE {}",
            quote_ident(&idx_name),
            quote_ident(&src.table_name),
            cols.join(", "),
            where_parts.join(" AND "),
        );
        Ok((idx_name, ddl))
    }
}

fn json_path(prop: &str) -> String {
    if prop.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        format!("$.{prop}")
    } else {
        format!("$.\"{}\"", prop.replace('"', "\\\""))
    }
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

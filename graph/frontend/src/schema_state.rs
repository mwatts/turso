//! In-memory graph catalog state stored on `Schema.dialect_schema`.
//!
//! Mirrors `postgres/frontend/schema_state.rs`: `SchemaStateRows` loads
//! `__turso_internal_g_{graphs,sources,roles,ext}` in deterministic order via
//! `Catalog::load_steps()` and installs `SchemaState` atomically only after the
//! final table finishes.

use std::collections::BTreeMap;
use std::sync::Arc;

use turso_core::namespace::NamespaceId;
use turso_core::schema::Schema;
use turso_core::{LimboError, LoadQuery, LoadStep, Row, SchemaLoad, Value};
use turso_graph_ir::{GraphId, RoleCardinality, RoleId, SourceTableId};

use crate::schema_init::{EXT_TABLE, GRAPHS_TABLE, ROLES_TABLE, SOURCES_TABLE};

/// Whether a registered source represents nodes or relationships.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Node,
    Relationship,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Relationship => "rel",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("node") {
            Some(Self::Node)
        } else if raw.eq_ignore_ascii_case("rel") || raw.eq_ignore_ascii_case("relationship") {
            Some(Self::Relationship)
        } else {
            None
        }
    }
}

/// One persisted or inferred role of a relationship source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredRole {
    pub id: RoleId,
    pub ordinal: usize,
    pub name: String,
    pub col_name: Option<String>,
    pub target_source_id: Option<SourceTableId>,
    pub discriminator_col: Option<String>,
    pub cardinality: RoleCardinality,
}

/// One persisted or inferred node/relationship source table of a graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredSource {
    pub id: SourceTableId,
    pub kind: SourceKind,
    pub name: String,
    pub table_name: String,
    pub id_col: String,
    pub roles: Vec<RegisteredRole>,
}

/// One keyed extension payload stored in `__turso_internal_g_ext`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionRecord {
    pub kind: String,
    pub name: String,
    pub body: Vec<u8>,
}

/// Complete catalog definition of one registered graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredGraph {
    pub id: GraphId,
    pub name: String,
    pub generation: i64,
    pub owned: bool,
    pub sources: Vec<RegisteredSource>,
    pub extensions: Vec<ExtensionRecord>,
}

impl RegisteredGraph {
    pub fn node_sources(&self) -> impl Iterator<Item = &RegisteredSource> {
        self.sources
            .iter()
            .filter(|source| source.kind == SourceKind::Node)
    }

    pub fn relationship_sources(&self) -> impl Iterator<Item = &RegisteredSource> {
        self.sources
            .iter()
            .filter(|source| source.kind == SourceKind::Relationship)
    }

    pub fn source_by_id(&self, id: SourceTableId) -> Option<&RegisteredSource> {
        self.sources.iter().find(|source| source.id == id)
    }

    pub fn source_by_name(&self, kind: SourceKind, name: &str) -> Option<&RegisteredSource> {
        self.sources
            .iter()
            .find(|source| source.kind == kind && source.name.eq_ignore_ascii_case(name))
    }

    /// Returns the user-table prefix for this owned graph (e.g. `g_social`),
    /// derived from its persisted node source table name so collision-suffixed
    /// prefixes (`g_<name>_<id>`) stay stable across reloads.
    pub fn owned_table_prefix(&self) -> String {
        if let Some(src) = self.node_sources().next() {
            if let Some(prefix) = src.table_name.strip_suffix("_nodes") {
                return prefix.to_owned();
            }
        }
        crate::schema_init::owned_graph_prefix(&self.name)
    }

    pub fn owned_nodes_table(&self) -> String {
        crate::schema_init::owned_nodes_table_for_prefix(&self.owned_table_prefix())
    }

    pub fn owned_labels_table(&self) -> String {
        crate::schema_init::owned_labels_table_for_prefix(&self.owned_table_prefix())
    }

    pub fn owned_edges_table(&self) -> String {
        crate::schema_init::owned_edges_table_for_prefix(&self.owned_table_prefix())
    }

    pub fn owned_roles_table(&self) -> String {
        crate::schema_init::owned_roles_table_for_prefix(&self.owned_table_prefix())
    }
}

/// Opaque dialect schema state kept on `Schema.dialect_schema`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaState {
    pub graphs: Vec<RegisteredGraph>,
}

impl SchemaState {
    pub fn graph_by_name(&self, name: &str) -> Option<&RegisteredGraph> {
        self.graphs
            .iter()
            .find(|graph| graph.name.eq_ignore_ascii_case(name))
    }

    pub fn graph_by_id(&self, id: GraphId) -> Option<&RegisteredGraph> {
        self.graphs.iter().find(|graph| graph.id == id)
    }
}

/// Reads the graph frontend's `SchemaState` from `schema.dialect_schema`.
pub(crate) fn schema_state(schema: &Schema) -> Option<&SchemaState> {
    schema.dialect_schema.as_ref()?.downcast_ref()
}

/// Returns the `LoadStep`s that load graph metadata into `Schema.dialect_schema`.
pub(crate) fn load_steps() -> Vec<Box<dyn LoadStep>> {
    vec![Box::new(SchemaStateRows::default())]
}

/// Tables loaded in deterministic dependency order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Table {
    Graphs,
    Sources,
    Roles,
    Ext,
}

impl Table {
    const ALL: [Table; 4] = [Table::Graphs, Table::Sources, Table::Roles, Table::Ext];

    fn query(self, schema: &Schema) -> Option<&'static str> {
        let (table, sql) = match self {
            Table::Graphs => (
                GRAPHS_TABLE,
                "SELECT id, name, generation, owned FROM __turso_internal_g_graphs ORDER BY id",
            ),
            Table::Sources => (
                SOURCES_TABLE,
                "SELECT id, graph_id, kind, name, table_name, id_col \
                 FROM __turso_internal_g_sources ORDER BY graph_id, id",
            ),
            Table::Roles => (
                ROLES_TABLE,
                "SELECT id, source_id, ordinal, name, col_name, target_source_id, \
                        discriminator_col, cardinality \
                 FROM __turso_internal_g_roles ORDER BY source_id, ordinal, id",
            ),
            Table::Ext => (
                EXT_TABLE,
                "SELECT graph_id, kind, name, body \
                 FROM __turso_internal_g_ext ORDER BY graph_id, kind, name",
            ),
        };
        schema
            .get_btree_table(NamespaceId::ROOT, table)
            .map(|_| sql)
    }
}

#[derive(Default)]
struct SchemaStateRows {
    next_index: usize,
    current: Option<Table>,
    graphs: BTreeMap<i64, RegisteredGraph>,
    source_to_graph: BTreeMap<i64, (i64, usize)>,
}

impl LoadStep for SchemaStateRows {
    fn next_query(&mut self, load: &mut SchemaLoad) -> turso_core::Result<Option<LoadQuery>> {
        while self.next_index < Table::ALL.len() {
            let table = Table::ALL[self.next_index];
            self.next_index += 1;
            if let Some(sql) = table.query(load.schema()) {
                self.current = Some(table);
                return Ok(Some(LoadQuery::engine_metadata_read(sql)));
            }
        }
        let state = SchemaState {
            graphs: std::mem::take(&mut self.graphs).into_values().collect(),
        };
        load.schema_mut()?.dialect_schema = Some(Arc::new(state));
        Ok(None)
    }

    fn row(&mut self, _load: &mut SchemaLoad, row: &Row) -> turso_core::Result<()> {
        let values = row.get_values().cloned().collect::<Vec<_>>();
        match self.current {
            Some(Table::Graphs) => self.push_graph(&values),
            Some(Table::Sources) => self.push_source(&values),
            Some(Table::Roles) => self.push_role(&values),
            Some(Table::Ext) => self.push_ext(&values),
            None => Ok(()),
        }
    }
}

impl SchemaStateRows {
    fn push_graph(&mut self, values: &[Value]) -> turso_core::Result<()> {
        let id = value_i64(values.first(), "graph.id")?;
        let name = value_text(values.get(1), "graph.name")?;
        let generation = value_i64(values.get(2), "graph.generation")?;
        let owned = value_i64(values.get(3), "graph.owned")? != 0;
        let graph_id = GraphId::new(u64::try_from(id).map_err(|_| invalid_catalog("graph.id"))?)
            .map_err(|_| invalid_catalog("graph.id"))?;
        self.graphs.insert(
            id,
            RegisteredGraph {
                id: graph_id,
                name,
                generation,
                owned,
                sources: Vec::new(),
                extensions: Vec::new(),
            },
        );
        Ok(())
    }

    fn push_source(&mut self, values: &[Value]) -> turso_core::Result<()> {
        let id = value_i64(values.first(), "source.id")?;
        let graph_id = value_i64(values.get(1), "source.graph_id")?;
        let kind_text = value_text(values.get(2), "source.kind")?;
        let kind = SourceKind::parse(&kind_text).ok_or_else(|| invalid_catalog("source.kind"))?;
        let name = value_text(values.get(3), "source.name")?;
        let table_name = value_text(values.get(4), "source.table_name")?;
        let id_col = value_text(values.get(5), "source.id_col")?;
        let source_id =
            SourceTableId::new(u64::try_from(id).map_err(|_| invalid_catalog("source.id"))?)
                .map_err(|_| invalid_catalog("source.id"))?;
        if let Some(graph) = self.graphs.get_mut(&graph_id) {
            let idx = graph.sources.len();
            graph.sources.push(RegisteredSource {
                id: source_id,
                kind,
                name,
                table_name,
                id_col,
                roles: Vec::new(),
            });
            self.source_to_graph.insert(id, (graph_id, idx));
        }
        Ok(())
    }

    fn push_role(&mut self, values: &[Value]) -> turso_core::Result<()> {
        let id = value_i64(values.first(), "role.id")?;
        let source_id = value_i64(values.get(1), "role.source_id")?;
        let ordinal = usize::try_from(value_i64(values.get(2), "role.ordinal")?)
            .map_err(|_| invalid_catalog("role.ordinal"))?;
        let name = value_text(values.get(3), "role.name")?;
        let col_name = value_opt_text(values.get(4), "role.col_name")?;
        let target_source_id = value_opt_i64(values.get(5), "role.target_source_id")?
            .map(|raw| {
                u64::try_from(raw)
                    .map_err(|_| invalid_catalog("role.target_source_id"))
                    .and_then(|v| {
                        SourceTableId::new(v).map_err(|_| invalid_catalog("role.target_source_id"))
                    })
            })
            .transpose()?;
        let discriminator_col = value_opt_text(values.get(6), "role.discriminator_col")?;
        let cardinality_text = value_text(values.get(7), "role.cardinality")?;
        let cardinality = parse_cardinality(&cardinality_text)?;
        let role_id = RoleId::new(u32::try_from(id).map_err(|_| invalid_catalog("role.id"))?)
            .map_err(|_| invalid_catalog("role.id"))?;
        if let Some(&(graph_id, source_idx)) = self.source_to_graph.get(&source_id) {
            if let Some(graph) = self.graphs.get_mut(&graph_id) {
                if let Some(source) = graph.sources.get_mut(source_idx) {
                    source.roles.push(RegisteredRole {
                        id: role_id,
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
        Ok(())
    }

    fn push_ext(&mut self, values: &[Value]) -> turso_core::Result<()> {
        let graph_id = value_i64(values.first(), "ext.graph_id")?;
        let kind = value_text(values.get(1), "ext.kind")?;
        let name = value_text(values.get(2), "ext.name")?;
        let body = value_blob(values.get(3), "ext.body")?;
        if let Some(graph) = self.graphs.get_mut(&graph_id) {
            graph.extensions.push(ExtensionRecord { kind, name, body });
        }
        Ok(())
    }
}

pub(crate) fn parse_cardinality(raw: &str) -> turso_core::Result<RoleCardinality> {
    if raw.eq_ignore_ascii_case("one") {
        Ok(RoleCardinality::One)
    } else if raw.eq_ignore_ascii_case("many") {
        Ok(RoleCardinality::Many)
    } else {
        Err(invalid_catalog("role.cardinality"))
    }
}

pub(crate) fn cardinality_str(cardinality: RoleCardinality) -> &'static str {
    match cardinality {
        RoleCardinality::One => "one",
        RoleCardinality::Many => "many",
    }
}

fn value_i64(value: Option<&Value>, field: &str) -> turso_core::Result<i64> {
    match value {
        Some(Value::Numeric(turso_core::Numeric::Integer(v))) => Ok(*v),
        _ => Err(invalid_catalog(field)),
    }
}

fn value_opt_i64(value: Option<&Value>, field: &str) -> turso_core::Result<Option<i64>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Numeric(turso_core::Numeric::Integer(v))) => Ok(Some(*v)),
        _ => Err(invalid_catalog(field)),
    }
}

fn value_text(value: Option<&Value>, field: &str) -> turso_core::Result<String> {
    match value {
        Some(Value::Text(text)) => Ok(text.as_str().to_owned()),
        _ => Err(invalid_catalog(field)),
    }
}

fn value_opt_text(value: Option<&Value>, field: &str) -> turso_core::Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Text(text)) => Ok(Some(text.as_str().to_owned())),
        _ => Err(invalid_catalog(field)),
    }
}

fn value_blob(value: Option<&Value>, field: &str) -> turso_core::Result<Vec<u8>> {
    match value {
        Some(Value::Blob(bytes)) => Ok(bytes.to_vec()),
        Some(Value::Text(text)) => Ok(text.as_str().as_bytes().to_vec()),
        _ => Err(invalid_catalog(field)),
    }
}

fn invalid_catalog(field: &str) -> LimboError {
    LimboError::Corrupt(format!("corrupt graph catalog column `{field}`"))
}

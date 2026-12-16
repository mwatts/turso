//! Graph virtual tables (`turso_graphs` and `graph_expand`).
//!
//! `DialectHost` registers both through `OpenOptions::native_module` (pure Rust,
//! nonblocking `IOResultOr<bool>` with `Completion::new_yield()`).
//! `AttachHost` registers thin `InternalVirtualTable` adapters dynamically via
//! `Connection::register_internal_vtab` with zero edits to `turso_core`.

use std::sync::Arc;

use parking_lot::RwLock;
use turso_ast as ast;
use turso_core::native_ext::{
    ConstraintInfo, ConstraintUsage, IndexInfo, OrderByInfo, VTabKind, VirtualTable,
    VirtualTableCursor, VirtualTableModule,
};
use turso_core::types::{IOCompletions, IOResultOr};
use turso_core::vtab::{column_definition, InternalVirtualTable, InternalVirtualTableCursor};
use turso_core::{
    Completion, Connection, IOResult, LimboError, Numeric, OpenOptions, Result, Value,
};
use turso_ext::ResultCode;
use turso_graph_ir::{GraphId, NodeId, RelationshipTypeId, RoleId};
use turso_graph_runtime::{
    NeverCancelled, Path, TraversalCursor, TraversalLimits, TraversalOrder, TraversalRequest,
    TraversalStep, Uniqueness,
};

use crate::hooks::GraphSessionState;
use crate::schema_state::{schema_state, SchemaState, SourceKind};

pub const TURSO_GRAPHS_VTAB_NAME: &str = "turso_graphs";
pub const GRAPH_EXPAND_VTAB_NAME: &str = "graph_expand";

const CURSOR_WORK_QUANTUM: u64 = 256;

const TURSO_GRAPHS_SCHEMA: &str = "CREATE TABLE turso_graphs (\
    graph_id INTEGER, graph_name TEXT, generation INTEGER, owned INTEGER, \
    kind TEXT, source_name TEXT, table_name TEXT, id_col TEXT, \
    start_col TEXT, end_col TEXT\
)";

const GRAPH_EXPAND_SCHEMA: &str = "CREATE TABLE graph_expand (\
    graph_id INTEGER HIDDEN, \
    start_node INTEGER HIDDEN, \
    rel_type INTEGER HIDDEN, \
    from_role INTEGER HIDDEN, \
    to_role INTEGER HIDDEN, \
    symmetric INTEGER HIDDEN, \
    min_hops INTEGER HIDDEN, \
    max_hops INTEGER HIDDEN, \
    end_node INTEGER, \
    hops INTEGER, \
    path_nodes TEXT, \
    path_rels TEXT\
)";

/// Registers `turso_graphs` and `graph_expand` as pure-Rust `native_ext` TVFs
/// on `OpenOptions` for `DialectHost`.
pub(crate) fn register_native_vtabs(options: OpenOptions) -> OpenOptions {
    options
        .native_module(
            TURSO_GRAPHS_VTAB_NAME,
            VTabKind::TableValuedFunction,
            TursoGraphsModule,
        )
        .native_module(
            GRAPH_EXPAND_VTAB_NAME,
            VTabKind::TableValuedFunction,
            GraphExpandModule,
        )
}

/// Registers `turso_graphs` and `graph_expand` dynamically on an existing
/// `Connection` for `AttachHost`.
pub(crate) fn register_attach_vtabs(
    conn: &Connection,
    session: Arc<GraphSessionState>,
) -> Result<()> {
    conn.register_internal_vtab(AttachTursoGraphsTable {
        session: session.clone(),
    })?;
    conn.register_internal_vtab(AttachGraphExpandTable { session })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// turso_graphs (DialectHost native_ext + AttachHost InternalVirtualTable)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct TursoGraphsModule;

impl VirtualTableModule for TursoGraphsModule {
    type Table = TursoGraphsTable;

    fn schema(&self, _args: &[Value]) -> Result<String> {
        Ok(TURSO_GRAPHS_SCHEMA.to_owned())
    }

    fn create(&self, _args: &[Value]) -> Result<Self::Table> {
        Ok(TursoGraphsTable)
    }

    fn innocuous(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct TursoGraphsTable;

impl VirtualTable for TursoGraphsTable {
    type Cursor = TursoGraphsCursor;

    fn open(&self, connection: Arc<Connection>) -> Result<Self::Cursor> {
        Ok(TursoGraphsCursor {
            conn: connection,
            attach_session: None,
            rows: Vec::new(),
            pos: 0,
        })
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        Ok(full_scan_index(constraints, 32, 1.0))
    }
}

struct TursoGraphsCursor {
    conn: Arc<Connection>,
    attach_session: Option<Arc<GraphSessionState>>,
    rows: Vec<Vec<Value>>,
    pos: usize,
}

impl TursoGraphsCursor {
    fn populate(&mut self) -> Result<()> {
        let state = self.resolve_schema_state()?;
        self.rows = project_turso_graphs_rows(&state);
        self.pos = 0;
        Ok(())
    }

    fn resolve_schema_state(&self) -> Result<SchemaState> {
        let current = self.conn.current_schema();
        if let Some(state) = schema_state(&current) {
            return Ok(state.clone());
        }
        if let Some(session) = &self.attach_session {
            if let Some(cached) = session.attach_catalog() {
                return Ok((*cached).clone());
            }
        }
        crate::catalog::load_catalog_from_tables(&self.conn)
            .map_err(|err| LimboError::InternalError(err.to_string()))
    }
}

impl VirtualTableCursor for TursoGraphsCursor {
    fn filter(
        &mut self,
        _args: &[Value],
        _idx_str: Option<&str>,
        _idx_num: i32,
    ) -> IOResultOr<bool> {
        self.populate()?;
        Ok(IOResult::Done(!self.rows.is_empty()))
    }

    fn next(&mut self) -> IOResultOr<bool> {
        self.pos += 1;
        Ok(IOResult::Done(self.pos < self.rows.len()))
    }

    fn column(&mut self, column: usize) -> IOResultOr<Value> {
        Ok(IOResult::Done(
            self.rows
                .get(self.pos)
                .and_then(|row| row.get(column))
                .cloned()
                .unwrap_or(Value::Null),
        ))
    }

    fn rowid(&self) -> i64 {
        self.pos as i64 + 1
    }
}

#[derive(Debug)]
struct AttachTursoGraphsTable {
    session: Arc<GraphSessionState>,
}

impl InternalVirtualTable for AttachTursoGraphsTable {
    fn name(&self) -> String {
        TURSO_GRAPHS_VTAB_NAME.to_owned()
    }

    fn columns(&self) -> Vec<ast::ColumnDefinition> {
        vec![
            column_definition("graph_id", "INTEGER"),
            column_definition("graph_name", "TEXT"),
            column_definition("generation", "INTEGER"),
            column_definition("owned", "INTEGER"),
            column_definition("kind", "TEXT"),
            column_definition("source_name", "TEXT"),
            column_definition("table_name", "TEXT"),
            column_definition("id_col", "TEXT"),
            column_definition("start_col", "TEXT"),
            column_definition("end_col", "TEXT"),
        ]
    }

    fn superuser_only(&self) -> bool {
        false
    }

    fn open(&self, conn: Arc<Connection>) -> Result<Arc<RwLock<dyn InternalVirtualTableCursor>>> {
        Ok(Arc::new(RwLock::new(TursoGraphsCursor {
            conn,
            attach_session: Some(self.session.clone()),
            rows: Vec::new(),
            pos: 0,
        })))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        Ok(full_scan_index(constraints, 32, 1.0))
    }
}

impl InternalVirtualTableCursor for TursoGraphsCursor {
    fn filter(&mut self, _args: &[Value], _idx_str: Option<String>, _idx_num: i32) -> Result<bool> {
        self.populate()?;
        Ok(!self.rows.is_empty())
    }

    fn next(&mut self) -> Result<bool> {
        self.pos += 1;
        Ok(self.pos < self.rows.len())
    }

    fn column(&self, column: usize) -> Result<Value> {
        Ok(self
            .rows
            .get(self.pos)
            .and_then(|row| row.get(column))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> i64 {
        self.pos as i64 + 1
    }
}

// ---------------------------------------------------------------------------
// graph_expand (DialectHost yielding native_ext + AttachHost InternalVirtualTable)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct GraphExpandModule;

impl VirtualTableModule for GraphExpandModule {
    type Table = GraphExpandTable;

    fn schema(&self, _args: &[Value]) -> Result<String> {
        Ok(GRAPH_EXPAND_SCHEMA.to_owned())
    }

    fn create(&self, _args: &[Value]) -> Result<Self::Table> {
        Ok(GraphExpandTable)
    }

    fn innocuous(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct GraphExpandTable;

impl VirtualTable for GraphExpandTable {
    type Cursor = GraphExpandCursor;

    fn open(&self, connection: Arc<Connection>) -> Result<Self::Cursor> {
        Ok(GraphExpandCursor::new(connection, None))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        Ok(expand_best_index(constraints, None))
    }
}

struct GraphExpandCursor {
    conn: Arc<Connection>,
    attach_session: Option<Arc<GraphSessionState>>,
    graph: Option<Arc<turso_graph_runtime::Graph>>,
    cursor: Option<TraversalCursor>,
    current: Option<Path>,
    rowid: i64,
}

impl GraphExpandCursor {
    fn new(conn: Arc<Connection>, attach_session: Option<Arc<GraphSessionState>>) -> Self {
        Self {
            conn,
            attach_session,
            graph: None,
            cursor: None,
            current: None,
            rowid: 0,
        }
    }

    fn init_traversal(&mut self, args: &[Value]) -> Result<bool> {
        self.current = None;
        self.cursor = None;
        self.graph = None;
        self.rowid = 0;

        let Some(graph_id_i64) = arg_i64(args.first()) else {
            return Ok(false);
        };
        let Some(start_node_i64) = arg_i64(args.get(1)) else {
            return Ok(false);
        };
        let rel_type = arg_i64(args.get(2)).filter(|&v| v > 0);
        let from_role = u32::try_from(arg_i64(args.get(3)).unwrap_or(1))
            .ok()
            .and_then(|v| RoleId::new(v).ok())
            .ok_or_else(|| LimboError::InvalidArgument("invalid from_role".into()))?;
        let to_role = u32::try_from(arg_i64(args.get(4)).unwrap_or(2))
            .ok()
            .and_then(|v| RoleId::new(v).ok())
            .ok_or_else(|| LimboError::InvalidArgument("invalid to_role".into()))?;
        let symmetric = arg_i64(args.get(5)).unwrap_or(0) != 0;
        let min_hops = arg_i64(args.get(6)).unwrap_or(1).max(0) as u32;
        let max_hops = arg_i64(args.get(7)).unwrap_or(8).max(0) as u32;

        let Ok(graph_id) = u64::try_from(graph_id_i64)
            .ok()
            .and_then(|v| GraphId::new(v).ok())
            .ok_or(())
        else {
            return Ok(false);
        };
        let session = self.session()?;
        let Some(cached) = session.get_snapshot(graph_id) else {
            return Ok(false);
        };
        let Ok(start) = u64::try_from(start_node_i64)
            .ok()
            .and_then(|v| NodeId::new(v).ok())
            .ok_or(())
        else {
            return Ok(false);
        };
        if !cached.graph.contains_node(start) {
            return Ok(false);
        }
        let relationship_types = match rel_type {
            Some(id) => {
                let Ok(rt) = u32::try_from(id)
                    .ok()
                    .and_then(|v| RelationshipTypeId::new(v).ok())
                    .ok_or(())
                else {
                    return Ok(false);
                };
                vec![rt]
            }
            None => Vec::new(),
        };
        let request = TraversalRequest {
            start,
            relationship_types,
            from_role,
            to_role,
            symmetric,
            min_hops,
            max_hops,
            order: TraversalOrder::BreadthFirst,
            uniqueness: Uniqueness::Trail,
            error_at_max_hops: false,
        };
        let cursor = TraversalCursor::new(&cached.graph, request, TraversalLimits::default())
            .map_err(|err| LimboError::InternalError(err.to_string()))?;
        self.graph = Some(cached.graph);
        self.cursor = Some(cursor);
        Ok(true)
    }

    fn step_yielding(&mut self) -> IOResultOr<bool> {
        let (Some(graph), Some(cursor)) = (self.graph.as_ref(), self.cursor.as_mut()) else {
            return Ok(IOResult::Done(false));
        };
        match cursor
            .step(graph, &NeverCancelled, CURSOR_WORK_QUANTUM)
            .map_err(|err| LimboError::InternalError(err.to_string()))?
        {
            TraversalStep::Path(path) => {
                self.rowid += 1;
                self.current = Some(path);
                Ok(IOResult::Done(true))
            }
            TraversalStep::Pending => Ok(IOResult::IO(IOCompletions(Completion::new_yield()))),
            TraversalStep::Done => {
                self.current = None;
                Ok(IOResult::Done(false))
            }
        }
    }

    fn step_blocking(&mut self) -> Result<bool> {
        let (Some(graph), Some(cursor)) = (self.graph.as_ref(), self.cursor.as_mut()) else {
            return Ok(false);
        };
        match cursor
            .next_path(graph, &NeverCancelled)
            .map_err(|err| LimboError::InternalError(err.to_string()))?
        {
            Some(path) => {
                self.rowid += 1;
                self.current = Some(path);
                Ok(true)
            }
            None => {
                self.current = None;
                Ok(false)
            }
        }
    }

    fn column_value(&self, column: usize) -> Value {
        let Some(path) = &self.current else {
            return Value::Null;
        };
        match column {
            8 => path
                .nodes
                .last()
                .map_or(Value::Null, |node| Value::from_i64(node.get() as i64)),
            9 => Value::from_i64(path.hop_count() as i64),
            10 => Value::build_text(
                serde_json::to_string(&path.nodes.iter().map(|n| n.get()).collect::<Vec<_>>())
                    .unwrap_or_else(|_| "[]".to_owned()),
            ),
            11 => Value::build_text(
                serde_json::to_string(
                    &path
                        .relationships
                        .iter()
                        .map(|r| r.get())
                        .collect::<Vec<_>>(),
                )
                .unwrap_or_else(|_| "[]".to_owned()),
            ),
            _ => Value::Null,
        }
    }

    fn session(&self) -> Result<&GraphSessionState> {
        if let Some(session) = &self.attach_session {
            return Ok(session.as_ref());
        }
        self.conn.context::<GraphSessionState>().ok_or_else(|| {
            LimboError::InternalError("GraphSessionState not attached to connection".into())
        })
    }
}

impl VirtualTableCursor for GraphExpandCursor {
    fn filter(
        &mut self,
        args: &[Value],
        _idx_str: Option<&str>,
        _idx_num: i32,
    ) -> IOResultOr<bool> {
        if self.cursor.is_none() && !self.init_traversal(args)? {
            return Ok(IOResult::Done(false));
        }
        self.step_yielding()
    }

    fn next(&mut self) -> IOResultOr<bool> {
        self.step_yielding()
    }

    fn column(&mut self, column: usize) -> IOResultOr<Value> {
        Ok(IOResult::Done(self.column_value(column)))
    }

    fn rowid(&self) -> i64 {
        self.rowid
    }
}

#[derive(Debug)]
struct AttachGraphExpandTable {
    session: Arc<GraphSessionState>,
}

impl InternalVirtualTable for AttachGraphExpandTable {
    fn name(&self) -> String {
        GRAPH_EXPAND_VTAB_NAME.to_owned()
    }

    fn columns(&self) -> Vec<ast::ColumnDefinition> {
        vec![
            column_definition("graph_id", "INTEGER HIDDEN"),
            column_definition("start_node", "INTEGER HIDDEN"),
            column_definition("rel_type", "INTEGER HIDDEN"),
            column_definition("from_role", "INTEGER HIDDEN"),
            column_definition("to_role", "INTEGER HIDDEN"),
            column_definition("symmetric", "INTEGER HIDDEN"),
            column_definition("min_hops", "INTEGER HIDDEN"),
            column_definition("max_hops", "INTEGER HIDDEN"),
            column_definition("end_node", "INTEGER"),
            column_definition("hops", "INTEGER"),
            column_definition("path_nodes", "TEXT"),
            column_definition("path_rels", "TEXT"),
        ]
    }

    fn superuser_only(&self) -> bool {
        false
    }

    fn open(&self, conn: Arc<Connection>) -> Result<Arc<RwLock<dyn InternalVirtualTableCursor>>> {
        Ok(Arc::new(RwLock::new(GraphExpandCursor::new(
            conn,
            Some(self.session.clone()),
        ))))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        Ok(expand_best_index(
            constraints,
            self.session.expand_estimate(),
        ))
    }
}

impl InternalVirtualTableCursor for GraphExpandCursor {
    fn filter(&mut self, args: &[Value], _idx_str: Option<String>, _idx_num: i32) -> Result<bool> {
        if !self.init_traversal(args)? {
            return Ok(false);
        }
        self.step_blocking()
    }

    fn next(&mut self) -> Result<bool> {
        self.step_blocking()
    }

    fn column(&self, column: usize) -> Result<Value> {
        Ok(self.column_value(column))
    }

    fn rowid(&self) -> i64 {
        self.rowid
    }
}

fn project_turso_graphs_rows(state: &SchemaState) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for graph in &state.graphs {
        for source in &graph.sources {
            let start_col = source
                .roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case("start"))
                .and_then(|r| r.col_name.as_deref());
            let end_col = source
                .roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case("end"))
                .and_then(|r| r.col_name.as_deref());
            rows.push(vec![
                Value::from_i64(graph.id.get() as i64),
                Value::build_text(graph.name.clone()),
                Value::from_i64(graph.generation),
                Value::from_i64(i64::from(graph.owned)),
                Value::build_text(match source.kind {
                    SourceKind::Node => "node".to_owned(),
                    SourceKind::Relationship => "rel".to_owned(),
                }),
                Value::build_text(source.name.clone()),
                Value::build_text(source.table_name.clone()),
                Value::build_text(source.id_col.clone()),
                start_col.map_or(Value::Null, |c| Value::build_text(c.to_owned())),
                end_col.map_or(Value::Null, |c| Value::build_text(c.to_owned())),
            ]);
        }
    }
    rows
}

fn full_scan_index(
    constraints: &[ConstraintInfo],
    estimated_rows: u32,
    estimated_cost: f64,
) -> IndexInfo {
    IndexInfo {
        idx_num: 0,
        idx_str: None,
        order_by_consumed: false,
        estimated_cost,
        estimated_rows,
        constraint_usages: constraints
            .iter()
            .map(|_| ConstraintUsage {
                argv_index: None,
                omit: false,
            })
            .collect(),
    }
}

fn expand_best_index(
    constraints: &[ConstraintInfo],
    hint: Option<crate::hooks::ExpandEstimate>,
) -> IndexInfo {
    let mut usages = Vec::with_capacity(constraints.len());
    for constraint in constraints {
        if constraint.usable && constraint.column_index < 8 {
            usages.push(ConstraintUsage {
                argv_index: Some(constraint.column_index + 1),
                omit: true,
            });
        } else {
            usages.push(ConstraintUsage {
                argv_index: None,
                omit: false,
            });
        }
    }
    let (estimated_rows, estimated_cost) = match hint {
        Some(h) => (h.estimated_rows, h.estimated_cost),
        None => (64, 64.0),
    };
    IndexInfo {
        idx_num: 0,
        idx_str: None,
        order_by_consumed: false,
        estimated_cost,
        estimated_rows,
        constraint_usages: usages,
    }
}

fn arg_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Numeric(Numeric::Integer(v))) => Some(*v),
        _ => None,
    }
}

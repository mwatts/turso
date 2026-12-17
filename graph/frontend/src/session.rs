//! `GraphConnection`: unified session handle for `DialectHost` and `AttachHost`.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::RwLock;
use turso_ast as ast;
use turso_core::connection::TransactionState;
use turso_core::schema::Schema;
use turso_core::{ConnectOpts, Connection, Database, Numeric, SessionRole, Value};
use turso_graph_ir::{GraphId, RelationshipTypeId};
use turso_graph_runtime::{BuildLimits, Graph};

use crate::catalog::{
    create_owned_graph, drop_graph, infer_graph_from_schema, load_catalog_from_tables,
    register_graph, upsert_extension, GraphRegistration,
};
use crate::constraints::{
    add_constraint, drop_constraint, get_semantic_overlay, list_constraints, set_semantic_overlay,
    GraphConstraint, RegisteredConstraint, SemanticOverlay,
};
use crate::ddl::execute_graph_ddl;
use crate::dialect::GRAPH_DIALECT_NAME;
use crate::error::{Error, Result};
use crate::fts::{
    create_fts_index, drop_fts_index, list_fts_indexes, search_fts, FtsHit, FtsIndexSpec,
    RegisteredFtsIndex,
};
use crate::functions::register_attach_functions;
use crate::hooks::{CachedSnapshot, ExpandEstimate, FreshnessStamp, GraphSessionState};
use crate::lower::mutation::bind_query_params;
use crate::lower::{compile_explain_query, compile_read_query, is_mutation_query, LowerOptions};
use crate::params::Parameters;
use crate::schema_init;
use crate::schema_state::{schema_state, RegisteredGraph, SchemaState};
use crate::snapshot::build_csr_snapshot;
use crate::statement::{DeferredStep, GraphStatement};
use crate::vtab::register_attach_vtabs;

/// Result rows together with inferred Cypher column value types.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub rows: Vec<Vec<Value>>,
    pub result_types: Vec<turso_graph_ir::ValueType>,
}

/// How a `GraphConnection` is bound to its underlying `turso_core::Connection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphHostMode {
    /// Connected to a `GraphDialect` database with `ConnectionHooks`,
    /// `Catalog::load_steps`, and pure-Rust `native_ext` extensions.
    DialectPinned,
    /// Attached to an existing foreign-dialect (typically `SqliteDialect`)
    /// connection with persistent `__turso_internal_g_*` catalog tables.
    AttachPersistent,
    /// Attached to an existing foreign-dialect connection in zero-DDL mode:
    /// graph sources and roles are inferred live from `turso_core::Schema`.
    AttachEphemeral,
}

/// A graph session bound to a `turso_core::Connection`.
pub struct GraphConnection {
    conn: Arc<Connection>,
    mode: GraphHostMode,
    session: Arc<GraphSessionState>,
    ephemeral_name: Option<String>,
    cached_schema: RwLock<Arc<Schema>>,
}

impl GraphConnection {
    /// Opens a `DialectHost` session on a `GraphDialect` database with
    /// superuser role and `GraphSessionState` `ConnectionHooks`.
    pub fn connect(db: &Arc<Database>) -> Result<Self> {
        Self::connect_with(db, ConnectOpts::new(SessionRole::Superuser))
    }

    /// Opens a `DialectHost` session with custom `ConnectOpts` (for example an
    /// encryption key or page codec).
    pub fn connect_with(db: &Arc<Database>, opts: ConnectOpts) -> Result<Self> {
        if db.dialect().name() != GRAPH_DIALECT_NAME {
            return Err(Error::catalog(format!(
                "GraphConnection::connect requires `{GRAPH_DIALECT_NAME}` dialect, got `{}`",
                db.dialect().name()
            )));
        }
        let session = Arc::new(GraphSessionState::default());
        let conn = db.connect_with_hooks(opts, session.clone())?;
        let schema = conn.current_schema();
        Ok(Self {
            conn,
            mode: GraphHostMode::DialectPinned,
            session,
            ephemeral_name: None,
            cached_schema: RwLock::new(schema),
        })
    }

    /// Attaches Cypher to an already-open `Connection` (typically
    /// `SqliteDialect`), bootstrapping `__turso_internal_g_*` tables if needed
    /// and registering Cypher functions and virtual tables dynamically.
    pub fn attach(conn: Arc<Connection>) -> Result<Self> {
        let session = Arc::new(GraphSessionState::default());
        bootstrap_attach_catalog(&conn)?;
        register_attach_functions(&conn);
        register_attach_vtabs(&conn, session.clone())?;
        let state = Arc::new(load_catalog_from_tables(&conn)?);
        session.set_attach_catalog(state);
        let schema = conn.current_schema();
        Ok(Self {
            conn,
            mode: GraphHostMode::AttachPersistent,
            session,
            ephemeral_name: None,
            cached_schema: RwLock::new(schema),
        })
    }

    /// Attaches Cypher to an already-open `Connection` without writing any
    /// `__turso_internal_g_*` tables. Graph node sources and relationship roles
    /// are inferred directly from `turso_core::Schema` (`BTreeTable` columns,
    /// primary keys, and foreign keys), so this works on read-only databases.
    pub fn attach_ephemeral(conn: Arc<Connection>, graph_name: impl Into<String>) -> Result<Self> {
        let graph_name = graph_name.into();
        let session = Arc::new(GraphSessionState::default());
        register_attach_functions(&conn);
        register_attach_vtabs(&conn, session.clone())?;
        let state = Arc::new(infer_graph_from_schema(&conn, &graph_name));
        session.set_attach_catalog(state);
        let schema = conn.current_schema();
        Ok(Self {
            conn,
            mode: GraphHostMode::AttachEphemeral,
            session,
            ephemeral_name: Some(graph_name),
            cached_schema: RwLock::new(schema),
        })
    }

    pub fn host_mode(&self) -> GraphHostMode {
        self.mode
    }

    pub fn inner(&self) -> &Arc<Connection> {
        &self.conn
    }

    /// Returns whether the underlying connection is currently inside a write
    /// transaction.
    pub fn in_write_transaction(&self) -> bool {
        matches!(self.conn.get_tx_state(), TransactionState::Write { .. })
    }

    /// Returns the active `SchemaState` for this connection, refreshing
    /// automatically in `AttachEphemeral` mode when the underlying `Schema`
    /// pointer changes.
    pub fn schema_state(&self) -> Result<Arc<SchemaState>> {
        match self.mode {
            GraphHostMode::DialectPinned => {
                let current = self.conn.current_schema();
                if let Some(state) = schema_state(&current) {
                    return Ok(Arc::new(state.clone()));
                }
                Ok(Arc::new(load_catalog_from_tables(&self.conn)?))
            }
            GraphHostMode::AttachPersistent => {
                if let Some(cached) = self.session.attach_catalog() {
                    return Ok(cached);
                }
                let loaded = Arc::new(load_catalog_from_tables(&self.conn)?);
                self.session.set_attach_catalog(loaded.clone());
                Ok(loaded)
            }
            GraphHostMode::AttachEphemeral => {
                let current = self.conn.current_schema();
                let schema_changed = !Arc::ptr_eq(&self.cached_schema.read(), &current);
                if schema_changed || self.session.attach_catalog().is_none() {
                    let name = self.ephemeral_name.as_deref().unwrap_or("default");
                    let inferred = Arc::new(infer_graph_from_schema(&self.conn, name));
                    self.session.set_attach_catalog(inferred.clone());
                    *self.cached_schema.write() = current;
                    return Ok(inferred);
                }
                Ok(self
                    .session
                    .attach_catalog()
                    .unwrap_or_else(|| Arc::new(SchemaState::default())))
            }
        }
    }

    /// Reloads persisted catalog tables into the session cache.
    pub fn refresh_catalog(&self) -> Result<Arc<SchemaState>> {
        match self.mode {
            GraphHostMode::DialectPinned => {
                crate::catalog::reload_dialect_schema(&self.conn)?;
                self.schema_state()
            }
            GraphHostMode::AttachPersistent => {
                let loaded = Arc::new(load_catalog_from_tables(&self.conn)?);
                self.session.set_attach_catalog(loaded.clone());
                *self.cached_schema.write() = self.conn.current_schema();
                Ok(loaded)
            }
            GraphHostMode::AttachEphemeral => {
                let name = self.ephemeral_name.as_deref().unwrap_or("default");
                let inferred = Arc::new(infer_graph_from_schema(&self.conn, name));
                self.session.set_attach_catalog(inferred.clone());
                *self.cached_schema.write() = self.conn.current_schema();
                Ok(inferred)
            }
        }
    }

    /// Lists all graphs visible to this connection.
    pub fn graphs(&self) -> Result<Vec<RegisteredGraph>> {
        Ok(self.schema_state()?.graphs.clone())
    }

    /// Creates a new owned graph backed by minimal `__turso_internal_g_{n,l,e}{id}`
    /// storage tables.
    pub fn create_owned_graph(
        &self,
        name: &str,
        include_many_roles: bool,
    ) -> Result<RegisteredGraph> {
        self.require_persistent_mode("create_owned_graph")?;
        let graph = create_owned_graph(&self.conn, name, include_many_roles)?;
        self.sync_after_catalog_write()?;
        Ok(graph)
    }

    /// Registers existing SQL tables as a named graph in `__turso_internal_g_*`.
    pub fn register_graph(&self, registration: &GraphRegistration) -> Result<RegisteredGraph> {
        self.require_persistent_mode("register_graph")?;
        let graph = register_graph(&self.conn, registration)?;
        self.sync_after_catalog_write()?;
        Ok(graph)
    }

    /// Drops a registered graph and any owned storage tables.
    pub fn drop_graph(&self, name: &str) -> Result<bool> {
        self.require_persistent_mode("drop_graph")?;
        let dropped = drop_graph(&self.conn, name)?;
        self.sync_after_catalog_write()?;
        Ok(dropped)
    }

    /// Stores or replaces one keyed extension payload (`semantic`,
    /// `constraint`, `fts`) in `__turso_internal_g_ext`.
    pub fn upsert_extension(
        &self,
        graph_id: GraphId,
        kind: &str,
        name: &str,
        body: &[u8],
    ) -> Result<()> {
        self.require_persistent_mode("upsert_extension")?;
        upsert_extension(&self.conn, graph_id, kind, name, body)?;
        self.sync_after_catalog_write()?;
        Ok(())
    }

    /// Creates a Turso FTS v2 index (`USING fts(...)`) on `graph_name` and
    /// persists its descriptor in `__turso_internal_g_ext`.
    pub fn create_fts_index(
        &self,
        graph_name: &str,
        spec: FtsIndexSpec,
    ) -> Result<RegisteredFtsIndex> {
        self.require_persistent_mode("create_fts_index")?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        let registered = create_fts_index(&self.conn, &graph, spec)?;
        self.sync_after_catalog_write()?;
        Ok(registered)
    }

    /// Drops a registered FTS v2 index from `graph_name`.
    pub fn drop_fts_index(&self, graph_name: &str, index_name: &str) -> Result<bool> {
        self.require_persistent_mode("drop_fts_index")?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        let dropped = drop_fts_index(&self.conn, &graph, index_name)?;
        self.sync_after_catalog_write()?;
        Ok(dropped)
    }

    /// Searches a registered FTS v2 index using `fts_match` / `fts_score`.
    pub fn search_fts(
        &self,
        graph_name: &str,
        index_name: &str,
        query: &str,
        limit: Option<i64>,
    ) -> Result<Vec<FtsHit>> {
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        search_fts(&self.conn, graph, index_name, query, limit)
    }

    /// Lists all registered FTS v2 indexes on `graph_name`.
    pub fn fts_indexes(&self, graph_name: &str) -> Result<Vec<RegisteredFtsIndex>> {
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        list_fts_indexes(graph)
    }

    /// Registers a graph constraint (compiling unique constraints into SQL
    /// `CREATE UNIQUE INDEX`) and persists it in `__turso_internal_g_ext`.
    pub fn add_constraint(
        &self,
        graph_name: &str,
        constraint: GraphConstraint,
    ) -> Result<RegisteredConstraint> {
        self.require_persistent_mode("add_constraint")?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        let reg = add_constraint(&self.conn, &graph, constraint)?;
        self.sync_after_catalog_write()?;
        Ok(reg)
    }

    /// Drops a registered graph constraint and any backing SQL unique index.
    pub fn drop_constraint(&self, graph_name: &str, constraint_name: &str) -> Result<bool> {
        self.require_persistent_mode("drop_constraint")?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        let dropped = drop_constraint(&self.conn, &graph, constraint_name)?;
        self.sync_after_catalog_write()?;
        Ok(dropped)
    }

    /// Lists all constraints registered on `graph_name`.
    pub fn constraints(&self, graph_name: &str) -> Result<Vec<RegisteredConstraint>> {
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        list_constraints(graph)
    }

    /// Persists a `SemanticOverlay` on `graph_name` in `__turso_internal_g_ext`.
    pub fn set_semantic_overlay(&self, graph_name: &str, overlay: &SemanticOverlay) -> Result<()> {
        self.require_persistent_mode("set_semantic_overlay")?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        set_semantic_overlay(&self.conn, &graph, overlay)?;
        self.sync_after_catalog_write()?;
        Ok(())
    }

    /// Returns the persisted `SemanticOverlay` on `graph_name`, if set.
    pub fn semantic_overlay(&self, graph_name: &str) -> Result<Option<SemanticOverlay>> {
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        get_semantic_overlay(graph)
    }

    /// Prepares a directly constructed `turso_ast::Stmt` via
    /// `Connection::prepare_ast_stmt`, preserving AST-based core reprepare.
    pub fn prepare_ast(&self, stmt: ast::Stmt) -> Result<GraphStatement> {
        let core_stmt = self.conn.prepare_ast_stmt(stmt)?;
        let schema = self.conn.current_schema();
        let state = self.schema_state()?;
        Ok(GraphStatement::from_core(core_stmt, schema, state))
    }

    /// Executes a `CREATE GRAPH ...` DDL statement, creating the backing tables
    /// and registering the graph in `__turso_internal_g_*`.
    pub fn execute_graph_ddl(&self, ddl_sql: &str) -> Result<RegisteredGraph> {
        self.require_persistent_mode("execute_graph_ddl")?;
        let parsed = turso_graph_cypher::parse_ddl(ddl_sql)?;
        let graph = execute_graph_ddl(&self.conn, &parsed)?;
        self.sync_after_catalog_write()?;
        Ok(graph)
    }

    /// Compiles a read-only Cypher query directly into `turso_ast::Select`
    /// and prepares it via `Connection::prepare_ast_stmt` (zero SQL string
    /// round-trips).
    pub fn prepare_cypher(&self, graph_name: &str, cypher: &str) -> Result<GraphStatement> {
        self.prepare_cypher_with_params(graph_name, cypher, &Parameters::new())
    }

    /// Compiles and prepares a read-only parameterized Cypher query with named
    /// `$param` bindings.
    pub fn prepare_cypher_with_params(
        &self,
        graph_name: &str,
        cypher: &str,
        params: &Parameters,
    ) -> Result<GraphStatement> {
        let query = turso_graph_cypher::parse(cypher)?;
        if is_mutation_query(&query) {
            return Err(Error::catalog(
                "mutating Cypher statements must run through `execute_cypher`",
            ));
        }
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        let compiled = compile_read_query(graph, &query, self.lower_options())?;
        let mut core_stmt = self
            .conn
            .prepare_ast_stmt(ast::Stmt::Select(compiled.select))?;
        bind_query_params(&mut core_stmt, &compiled.param_order, params)?;
        let schema = self.conn.current_schema();
        Ok(GraphStatement::from_core(core_stmt, schema, state))
    }

    /// Executes any Cypher read or mutation query against `graph_name` and
    /// collects result rows.
    pub fn execute_cypher(&self, graph_name: &str, cypher: &str) -> Result<Vec<Vec<Value>>> {
        self.execute_cypher_with_params(graph_name, cypher, &Parameters::new())
    }

    /// Executes any parameterized Cypher read or mutation query against
    /// `graph_name` and collects result rows.
    pub fn execute_cypher_with_params(
        &self,
        graph_name: &str,
        cypher: &str,
        params: &Parameters,
    ) -> Result<Vec<Vec<Value>>> {
        Ok(self.execute_cypher_typed(graph_name, cypher, params)?.rows)
    }

    /// Executes any parameterized Cypher read or mutation query against
    /// `graph_name` and returns both rows and inferred column value types.
    pub fn execute_cypher_typed(
        &self,
        graph_name: &str,
        cypher: &str,
        params: &Parameters,
    ) -> Result<QueryResult> {
        let query = turso_graph_cypher::parse(cypher)?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        if is_mutation_query(&query) {
            let (rows, result_types) = crate::lower::mutation::execute_mutation(
                &self.conn,
                &graph,
                &query,
                params,
                self.lower_options(),
            )?;
            self.session.invalidate_snapshots();
            Ok(QueryResult { rows, result_types })
        } else {
            let compiled = compile_read_query(&graph, &query, self.lower_options())?;
            let mut core_stmt = self
                .conn
                .prepare_ast_stmt(ast::Stmt::Select(compiled.select))?;
            bind_query_params(&mut core_stmt, &compiled.param_order, params)?;
            let schema = self.conn.current_schema();
            let mut stmt = GraphStatement::from_core(core_stmt, schema, state);
            Ok(QueryResult {
                rows: stmt.run_collect_rows()?,
                result_types: compiled.result_types,
            })
        }
    }

    /// Runs `EXPLAIN QUERY PLAN` (text or `FORMAT=JSON`) on a read-only Cypher
    /// query compiled directly to `turso_ast`.
    pub fn explain_cypher(
        &self,
        graph_name: &str,
        cypher: &str,
        json_format: bool,
    ) -> Result<Vec<Vec<Value>>> {
        let query = turso_graph_cypher::parse(cypher)?;
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?;
        let (cmd, param_order) =
            compile_explain_query(graph, &query, self.lower_options(), json_format)?;
        let mut core_stmt = self.conn.prepare_translated_cmd(cmd, cypher)?;
        bind_query_params(&mut core_stmt, &param_order, &Parameters::new())?;
        let schema = self.conn.current_schema();
        let mut stmt = GraphStatement::from_core(core_stmt, schema, state);
        stmt.run_collect_rows()
    }

    /// Builds (and installs into the session cache) a CSR `Graph` snapshot from
    /// canonical SQLite / owned storage tables for `graph_name`. Returns the
    /// built snapshot and its relationship-type name -> `RelationshipTypeId`
    /// map for `graph_expand` and `turso_graph_runtime` traversals.
    pub fn build_snapshot(
        &self,
        graph_name: &str,
        limits: BuildLimits,
    ) -> Result<(Arc<Graph>, HashMap<String, RelationshipTypeId>)> {
        let state = self.schema_state()?;
        let graph = state
            .graph_by_name(graph_name)
            .ok_or_else(|| Error::catalog(format!("unknown graph `{graph_name}`")))?
            .clone();
        let (csr, rel_types) = build_csr_snapshot(&self.conn, &graph, limits)?;
        self.install_snapshot(graph.id, csr.clone())?;
        Ok((csr, rel_types))
    }

    /// Prepares raw SQLite SQL directly against the underlying connection.
    pub fn prepare_sqlite(&self, sql: &str) -> Result<GraphStatement> {
        let core_stmt = self.conn.prepare_sqlite(sql)?;
        let schema = self.conn.current_schema();
        let state = self.schema_state()?;
        Ok(GraphStatement::from_core(core_stmt, schema, state))
    }

    /// Builds a multi-step deferred statement over compiled AST steps.
    pub fn prepare_deferred(&self, steps: Vec<DeferredStep>) -> Result<GraphStatement> {
        let schema = self.conn.current_schema();
        let state = self.schema_state()?;
        Ok(GraphStatement::deferred(
            self.conn.clone(),
            steps,
            schema,
            state,
        ))
    }

    /// Installs an in-memory CSR snapshot for `graph_id` stamped with the
    /// current `(total_changes, data_version, tx_state, rollback_epoch)`.
    pub fn install_snapshot(&self, graph_id: GraphId, graph: Arc<Graph>) -> Result<()> {
        let stamp = self.current_freshness_stamp()?;
        self.session
            .put_snapshot(graph_id, CachedSnapshot { graph, stamp });
        Ok(())
    }

    /// Checks whether the cached CSR snapshot for `graph_id` is still fresh
    /// without touching `core/` (`total_changes` + `PRAGMA data_version` +
    /// `get_tx_state` + `ConnectionHooks` rollback epoch).
    pub fn snapshot_is_fresh(&self, graph_id: GraphId) -> Result<bool> {
        let stamp = self.current_freshness_stamp()?;
        Ok(self
            .session
            .get_snapshot(graph_id)
            .is_some_and(|cached| cached.stamp == stamp))
    }

    /// Sets a per-session cost/row estimate hint for `graph_expand`.
    pub fn set_expand_estimate(&self, estimated_rows: u32, estimated_cost: f64) {
        self.session.set_expand_estimate(Some(ExpandEstimate {
            estimated_rows,
            estimated_cost,
        }));
    }

    /// Clears all cached CSR snapshots on this session.
    pub fn clear_snapshots(&self) {
        self.session.invalidate_snapshots();
    }

    fn lower_options(&self) -> LowerOptions {
        LowerOptions {
            use_typed_calls: self.mode == GraphHostMode::DialectPinned,
        }
    }

    fn require_persistent_mode(&self, operation: &str) -> Result<()> {
        if self.mode == GraphHostMode::AttachEphemeral {
            return Err(Error::catalog(format!(
                "`{operation}` is not available in zero-DDL `AttachEphemeral` mode"
            )));
        }
        Ok(())
    }

    fn sync_after_catalog_write(&self) -> Result<()> {
        self.session.invalidate_snapshots();
        match self.mode {
            GraphHostMode::DialectPinned => {
                crate::catalog::reload_dialect_schema(&self.conn)?;
            }
            GraphHostMode::AttachPersistent => {
                let loaded = Arc::new(load_catalog_from_tables(&self.conn)?);
                self.session.set_attach_catalog(loaded);
            }
            GraphHostMode::AttachEphemeral => {}
        }
        *self.cached_schema.write() = self.conn.current_schema();
        Ok(())
    }

    fn current_freshness_stamp(&self) -> Result<FreshnessStamp> {
        let in_write_tx = self.session.observe_tx_state(&self.conn);
        let total_changes = self.conn.total_changes();
        let data_version = query_data_version(&self.conn)?;
        let rollback_epoch = self.session.rollback_epoch();
        Ok(FreshnessStamp {
            total_changes,
            data_version,
            in_write_tx,
            rollback_epoch,
        })
    }
}

fn bootstrap_attach_catalog(conn: &Arc<Connection>) -> Result<()> {
    let schema = conn.current_schema();
    let statements = schema_init::initialize_statements(&schema, false)?.collect::<Vec<_>>();
    if statements.is_empty() {
        return Ok(());
    }
    let needs_tx = conn.get_auto_commit();
    if needs_tx {
        let mut begin = conn.prepare_engine_schema_statement("BEGIN IMMEDIATE")?;
        begin.run_ignore_rows()?;
    }
    let result = (|| -> Result<()> {
        for sql in &statements {
            let mut stmt = conn.prepare_engine_schema_statement(sql)?;
            stmt.run_ignore_rows()?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        if needs_tx {
            if let Ok(mut rb) = conn.prepare_engine_schema_statement("ROLLBACK") {
                let _ = rb.run_ignore_rows();
            }
        }
        return Err(err);
    }
    if needs_tx {
        let mut commit = conn.prepare_engine_schema_statement("COMMIT")?;
        commit.run_ignore_rows()?;
    }
    Ok(())
}

fn query_data_version(conn: &Arc<Connection>) -> Result<i64> {
    let mut stmt = conn.prepare_internal("PRAGMA data_version")?;
    let rows = stmt.run_collect_rows()?;
    match rows.first().and_then(|row| row.first()) {
        Some(Value::Numeric(Numeric::Integer(v))) => Ok(*v),
        _ => Ok(0),
    }
}

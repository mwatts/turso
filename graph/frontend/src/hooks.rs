//! Per-connection graph session state, CSR snapshot cache, and `ConnectionHooks`.
//!
//! `DialectHost` attaches `Arc<GraphSessionState>` to `Connection` via
//! `Database::connect_with_hooks` and reads it inside `native_ext` vtabs via
//! `conn.context::<GraphSessionState>()`. `AttachHost` holds the same
//! `Arc<GraphSessionState>` on `GraphConnection` and shares it with dynamically
//! registered `InternalVirtualTable` instances, avoiding thread-locals.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::RwLock;
use turso_core::connection::TransactionState;
use turso_core::{Connection, ConnectionHooks, SavepointMemo};
use turso_graph_ir::{GraphId, RelationshipTypeId};
use turso_graph_runtime::Graph;

use crate::lower::ProcedureSpec;
use crate::schema_state::SchemaState;

/// Freshness stamp captured when a CSR snapshot was built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FreshnessStamp {
    pub(crate) total_changes: i64,
    pub(crate) data_version: i64,
    pub(crate) in_write_tx: bool,
    pub(crate) rollback_epoch: u64,
}

/// Cached CSR adjacency snapshot for one graph.
#[derive(Clone)]
pub(crate) struct CachedSnapshot {
    pub(crate) graph: Arc<Graph>,
    pub(crate) rel_type_ids: HashMap<String, RelationshipTypeId>,
    pub(crate) stamp: FreshnessStamp,
}

/// Per-query expand planner hint stored on the session (replaces thread-local
/// `EXPAND_SITES`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExpandEstimate {
    pub(crate) estimated_rows: u32,
    pub(crate) estimated_cost: f64,
}

#[derive(Default)]
struct InnerState {
    snapshots: HashMap<GraphId, CachedSnapshot>,
    rollback_epoch: u64,
    was_in_write_tx: bool,
    expand_estimate: Option<ExpandEstimate>,
    attach_catalog: Option<Arc<SchemaState>>,
    procedures: Vec<ProcedureSpec>,
}

/// Shared session state for both `DialectHost` and `AttachHost`.
#[derive(Default)]
pub(crate) struct GraphSessionState {
    inner: RwLock<InnerState>,
}

impl std::fmt::Debug for GraphSessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.read();
        f.debug_struct("GraphSessionState")
            .field("snapshot_count", &inner.snapshots.len())
            .field("rollback_epoch", &inner.rollback_epoch)
            .finish()
    }
}

#[derive(Debug)]
struct SavepointEpoch;

impl GraphSessionState {
    pub(crate) fn rollback_epoch(&self) -> u64 {
        self.inner.read().rollback_epoch
    }

    pub(crate) fn invalidate_snapshots(&self) {
        let mut inner = self.inner.write();
        inner.snapshots.clear();
        inner.rollback_epoch = inner.rollback_epoch.saturating_add(1);
    }

    pub(crate) fn get_snapshot(&self, graph_id: GraphId) -> Option<CachedSnapshot> {
        self.inner.read().snapshots.get(&graph_id).cloned()
    }

    pub(crate) fn put_snapshot(&self, graph_id: GraphId, snapshot: CachedSnapshot) {
        self.inner.write().snapshots.insert(graph_id, snapshot);
    }

    /// Detects write-transaction transitions on `AttachHost` connections that
    /// lack `ConnectionHooks`. Leaving a write transaction drops cached
    /// session snapshots so rolled-back writes are never visible.
    pub(crate) fn observe_tx_state(&self, conn: &Connection) -> bool {
        let in_write = matches!(conn.get_tx_state(), TransactionState::Write { .. });
        let mut inner = self.inner.write();
        if inner.was_in_write_tx && !in_write {
            inner.snapshots.clear();
            inner.rollback_epoch = inner.rollback_epoch.saturating_add(1);
        }
        inner.was_in_write_tx = in_write;
        in_write
    }

    pub(crate) fn set_expand_estimate(&self, estimate: Option<ExpandEstimate>) {
        self.inner.write().expand_estimate = estimate;
    }

    pub(crate) fn expand_estimate(&self) -> Option<ExpandEstimate> {
        self.inner.read().expand_estimate
    }

    pub(crate) fn set_attach_catalog(&self, state: Arc<SchemaState>) {
        self.inner.write().attach_catalog = Some(state);
    }

    pub(crate) fn attach_catalog(&self) -> Option<Arc<SchemaState>> {
        self.inner.read().attach_catalog.clone()
    }

    pub(crate) fn register_procedure(&self, spec: ProcedureSpec) {
        let mut inner = self.inner.write();
        inner
            .procedures
            .retain(|existing| !existing.name.eq_ignore_ascii_case(&spec.name));
        inner.procedures.push(spec);
    }

    pub(crate) fn clear_procedures(&self) {
        self.inner.write().procedures.clear();
    }

    pub(crate) fn procedures(&self) -> Arc<[ProcedureSpec]> {
        Arc::from(self.inner.read().procedures.as_slice())
    }
}

impl ConnectionHooks for GraphSessionState {
    fn root_statement_ended(&self, _conn: &Connection, failed: bool) {
        if failed {
            self.invalidate_snapshots();
        }
    }

    fn transaction_rolled_back(&self, _conn: &Connection) {
        self.invalidate_snapshots();
    }

    fn savepoint_created(&self, _conn: &Connection) -> SavepointMemo {
        Arc::new(SavepointEpoch)
    }

    fn rolled_back_to_savepoint(&self, _conn: &Connection, _memo: &SavepointMemo) {
        self.invalidate_snapshots();
    }
}

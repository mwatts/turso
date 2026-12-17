//! Driven port (`CatalogHostPort`) and concrete adapters separating the
//! `GraphConnection` session façade from host-specific catalog resolution
//! (`DialectHost` vs `AttachHost` persistent & ephemeral modes).

use std::fmt;
use std::sync::Arc;

use parking_lot::RwLock;
use turso_core::schema::Schema;
use turso_core::Connection;

use crate::catalog::{infer_graph_from_schema, load_catalog_from_tables, reload_dialect_schema};
use crate::error::Result;
use crate::hooks::GraphSessionState;
use crate::schema_state::{schema_state, SchemaState};
use crate::session::GraphHostMode;

/// Driven port abstracting catalog loading, refreshing, and write-sync
/// across `DialectHost` (`GraphDialect`) and `AttachHost` (foreign-dialect)
/// adapters.
pub(crate) trait CatalogHostPort: fmt::Debug + Send + Sync {
    /// Returns the public host mode classification.
    fn mode(&self) -> GraphHostMode;

    /// Returns whether this host supports dialect-pinned typed function calls.
    fn supports_typed_calls(&self) -> bool;

    /// Returns whether persistent `__turso_internal_g_*` catalog writes are allowed.
    fn allows_catalog_writes(&self) -> bool;

    /// Loads the active `SchemaState` for `conn`.
    fn load_schema_state(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>>;

    /// Forces a reload of catalog state into `session`.
    fn refresh_catalog(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>>;

    /// Synchronizes catalog caches after a catalog DDL or registration write.
    fn sync_after_catalog_write(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<()>;
}

/// Adapter for `GraphDialect` connections backed by `Catalog::load_steps` and
/// `ConnectionHooks`.
#[derive(Debug, Default)]
pub(crate) struct DialectCatalogAdapter;

impl CatalogHostPort for DialectCatalogAdapter {
    fn mode(&self) -> GraphHostMode {
        GraphHostMode::DialectPinned
    }

    fn supports_typed_calls(&self) -> bool {
        true
    }

    fn allows_catalog_writes(&self) -> bool {
        true
    }

    fn load_schema_state(
        &self,
        conn: &Arc<Connection>,
        _session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        let current = conn.current_schema();
        if let Some(state) = schema_state(&current) {
            return Ok(Arc::new(state.clone()));
        }
        Ok(Arc::new(load_catalog_from_tables(conn)?))
    }

    fn refresh_catalog(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        reload_dialect_schema(conn)?;
        self.load_schema_state(conn, session)
    }

    fn sync_after_catalog_write(
        &self,
        conn: &Arc<Connection>,
        _session: &GraphSessionState,
    ) -> Result<()> {
        reload_dialect_schema(conn)
    }
}

/// Adapter for `AttachHost` persistent connections (`__turso_internal_g_*`
/// tables over a foreign-dialect `Connection`).
#[derive(Debug, Default)]
pub(crate) struct AttachPersistentAdapter;

impl CatalogHostPort for AttachPersistentAdapter {
    fn mode(&self) -> GraphHostMode {
        GraphHostMode::AttachPersistent
    }

    fn supports_typed_calls(&self) -> bool {
        false
    }

    fn allows_catalog_writes(&self) -> bool {
        true
    }

    fn load_schema_state(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        if let Some(cached) = session.attach_catalog() {
            return Ok(cached);
        }
        let loaded = Arc::new(load_catalog_from_tables(conn)?);
        session.set_attach_catalog(loaded.clone());
        Ok(loaded)
    }

    fn refresh_catalog(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        let loaded = Arc::new(load_catalog_from_tables(conn)?);
        session.set_attach_catalog(loaded.clone());
        Ok(loaded)
    }

    fn sync_after_catalog_write(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<()> {
        let loaded = Arc::new(load_catalog_from_tables(conn)?);
        session.set_attach_catalog(loaded);
        Ok(())
    }
}

/// Adapter for zero-DDL `AttachEphemeral` connections inferring graph metadata
/// live from `turso_core::Schema` pointer changes.
pub(crate) struct AttachEphemeralAdapter {
    graph_name: String,
    cached_schema: RwLock<Arc<Schema>>,
}

impl fmt::Debug for AttachEphemeralAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachEphemeralAdapter")
            .field("graph_name", &self.graph_name)
            .finish_non_exhaustive()
    }
}

impl AttachEphemeralAdapter {
    pub(crate) fn new(graph_name: String, initial_schema: Arc<Schema>) -> Self {
        Self {
            graph_name,
            cached_schema: RwLock::new(initial_schema),
        }
    }
}

impl CatalogHostPort for AttachEphemeralAdapter {
    fn mode(&self) -> GraphHostMode {
        GraphHostMode::AttachEphemeral
    }

    fn supports_typed_calls(&self) -> bool {
        false
    }

    fn allows_catalog_writes(&self) -> bool {
        false
    }

    fn load_schema_state(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        let current = conn.current_schema();
        let schema_changed = !Arc::ptr_eq(&self.cached_schema.read(), &current);
        if schema_changed || session.attach_catalog().is_none() {
            let inferred = Arc::new(infer_graph_from_schema(conn, &self.graph_name));
            session.set_attach_catalog(inferred.clone());
            *self.cached_schema.write() = current;
            return Ok(inferred);
        }
        Ok(session
            .attach_catalog()
            .unwrap_or_else(|| Arc::new(SchemaState::default())))
    }

    fn refresh_catalog(
        &self,
        conn: &Arc<Connection>,
        session: &GraphSessionState,
    ) -> Result<Arc<SchemaState>> {
        let inferred = Arc::new(infer_graph_from_schema(conn, &self.graph_name));
        session.set_attach_catalog(inferred.clone());
        *self.cached_schema.write() = conn.current_schema();
        Ok(inferred)
    }

    fn sync_after_catalog_write(
        &self,
        conn: &Arc<Connection>,
        _session: &GraphSessionState,
    ) -> Result<()> {
        *self.cached_schema.write() = conn.current_schema();
        Ok(())
    }
}

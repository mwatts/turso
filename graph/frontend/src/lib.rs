//! Cypher graph frontend for Turso.
//!
//! Aligned with `postgres/frontend` multi-frontend conventions and requiring
//! zero changes to `turso_core`:
//! - `DialectHost`: `GraphDialect` + `DialectChecks` + `DialectTyping` +
//!   `Catalog::load_steps` + pure-Rust `native_ext` + `ConnectionHooks`.
//! - `AttachHost`: `GraphConnection::attach` and `attach_ephemeral` over any
//!   existing `Arc<turso_core::Connection>` using `turso_core::Schema`
//!   reflection and public `Connection` APIs.

#![deny(unsafe_code)]

mod catalog;
mod constraints;
mod ddl;
mod dialect;
mod error;
mod fts;
mod functions;
mod hooks;
mod lower;
mod open;
mod params;
mod port;
mod schema_init;
mod schema_state;
mod session;
mod snapshot;
mod statement;
mod typing_hook;
mod vtab;

pub use catalog::{
    GraphRegistration, NodeSourceRegistration, RelationshipSourceRegistration,
    RoleSourceRegistration,
};
pub use constraints::{GraphConstraint, RegisteredConstraint, SemanticOverlay};
pub use dialect::{GraphDialect, GRAPH_DIALECT_NAME};
pub use error::{
    Error, ErrorReport, Result, STATUS_CATALOG_ERROR, STATUS_CONSTRAINT_VIOLATION,
    STATUS_DATA_EXCEPTION, STATUS_DIVISION_BY_ZERO, STATUS_FEATURE_NOT_SUPPORTED,
    STATUS_INTERNAL_ERROR, STATUS_SYNTAX_ERROR,
};
pub use fts::{FtsHit, FtsIndexSpec, RegisteredFtsIndex};
pub use lower::{ProcedureSpec, ProcedureValue};
pub use open::{open_database, open_database_async, open_database_with_io, OpenDatabaseState};
pub use params::{strip_explain_prefix, Parameters};
pub use schema_init::{
    owned_edges_table, owned_graph_prefix, owned_labels_table, owned_nodes_table, owned_roles_table,
};
pub use schema_state::{
    ExtensionRecord, RegisteredGraph, RegisteredRole, RegisteredSource, SchemaState, SourceKind,
};
pub use session::{GraphConnection, GraphHostMode, QueryResult};
pub use snapshot::{DEFAULT_END_ROLE_ID, DEFAULT_START_ROLE_ID};
pub use statement::{DeferredStep, GraphStatement};
pub use typing_hook::TypingMode;
pub use vtab::{GRAPH_EXPAND_VTAB_NAME, TURSO_GRAPHS_VTAB_NAME};

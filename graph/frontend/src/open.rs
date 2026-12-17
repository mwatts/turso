//! Resumable and blocking database open for `GraphDialect`.
//!
//! Mirrors `postgres/frontend/open.rs`: opens the database with `GraphDialect`,
//! runs missing `schema_init` DDL in one `BEGIN IMMEDIATE ... COMMIT`
//! transaction, and reloads schema state non-blockingly.

use std::collections::VecDeque;
use std::sync::Arc;

use turso_core::{
    ConnectAsyncState, ConnectOpts, Connection, Database, DatabaseOpts, IOResult, LimboError,
    OpenDbAsyncState, OpenFlags, OpenOptions, ReparseSchemaState, SessionRole, Statement, IO,
};

use crate::dialect::{GraphDialect, GRAPH_DIALECT_NAME};
use crate::error::Result;

/// Resumable graph database opening, including catalog initialization.
#[derive(Default)]
pub struct OpenDatabaseState {
    phase: OpenPhase,
    core: OpenDbAsyncState,
    connect: ConnectAsyncState,
    reparse: ReparseSchemaState,
    db: Option<Arc<Database>>,
    conn: Option<Arc<Connection>>,
    queries: VecDeque<String>,
    statement: Option<Statement>,
}

impl std::fmt::Debug for OpenDatabaseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenDatabaseState")
            .field("phase", &self.phase)
            .field("pending_queries", &self.queries.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
enum OpenPhase {
    #[default]
    Opening,
    Connecting,
    Beginning,
    Initializing,
    Reloading,
    Committing,
    Done,
}

/// Opens a graph database and initializes its catalog before returning it.
/// `options` must use `GraphDialect`.
pub fn open_database_async(
    state: &mut OpenDatabaseState,
    io: Arc<dyn IO>,
    path: &str,
    options: &OpenOptions,
    connect_opts: ConnectOpts,
) -> turso_core::types::IOResultOr<Arc<Database>> {
    loop {
        match state.phase {
            OpenPhase::Opening => {
                let db = match Database::open_async(&mut state.core, io.clone(), path, options)? {
                    IOResult::Done(value) => value,
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                };
                if db.dialect().name() != GRAPH_DIALECT_NAME {
                    return Err(Box::new(LimboError::InvalidArgument(
                        "graph opening requires GraphDialect".into(),
                    )));
                }
                state.db = Some(db);
                state.phase = OpenPhase::Connecting;
            }
            OpenPhase::Connecting => {
                let db = state.db.as_ref().expect("db set in Opening");
                let conn = match db.connect_async(connect_opts.clone(), &mut state.connect)? {
                    IOResult::Done(value) => value,
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                };
                let schema = conn.current_schema();
                let mut statements =
                    crate::schema_init::initialize_statements(&schema, db.is_readonly())?;
                if statements.next().is_none() {
                    state.phase = OpenPhase::Done;
                    return Ok(IOResult::Done(state.db.take().expect("db present")));
                }
                state.statement = Some(conn.prepare_engine_schema_statement("BEGIN IMMEDIATE")?);
                state.conn = Some(conn);
                state.phase = OpenPhase::Beginning;
            }
            OpenPhase::Beginning => {
                match state
                    .statement
                    .as_mut()
                    .expect("BEGIN statement present")
                    .run_ignore_rows_nonblock()?
                {
                    IOResult::Done(()) => {}
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                }
                state.statement = None;
                let schema = state.conn.as_ref().expect("conn present").current_schema();
                let read_only = state.db.as_ref().expect("db present").is_readonly();
                state.queries =
                    crate::schema_init::initialize_statements(&schema, read_only)?.collect();
                state.phase = OpenPhase::Initializing;
            }
            OpenPhase::Initializing => {
                let conn = state.conn.as_ref().expect("conn present");
                if state.statement.is_none() {
                    let Some(sql) = state.queries.pop_front() else {
                        state.phase = OpenPhase::Reloading;
                        continue;
                    };
                    state.statement = Some(conn.prepare_engine_schema_statement(&sql)?);
                }
                match state
                    .statement
                    .as_mut()
                    .expect("init statement present")
                    .run_ignore_rows_nonblock()?
                {
                    IOResult::Done(()) => {}
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                }
                state.statement = None;
            }
            OpenPhase::Reloading => {
                let conn = state.conn.as_ref().expect("conn present");
                match conn.reparse_schema_nonblock(&mut state.reparse)? {
                    IOResult::Done(()) => {}
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                }
                state.statement = Some(conn.prepare_engine_schema_statement("COMMIT")?);
                state.phase = OpenPhase::Committing;
            }
            OpenPhase::Committing => {
                match state
                    .statement
                    .as_mut()
                    .expect("COMMIT statement present")
                    .run_ignore_rows_nonblock()?
                {
                    IOResult::Done(()) => {}
                    IOResult::IO(completions) => return Ok(IOResult::IO(completions)),
                }
                state.statement = None;
                state.phase = OpenPhase::Done;
                return Ok(IOResult::Done(state.db.take().expect("db present")));
            }
            OpenPhase::Done => panic!("graph open_database_async called after completion"),
        }
    }
}

/// Opens a `GraphDialect` database synchronously using the default IO backend
/// for `path` (or `vfs`).
pub fn open_database(
    path: &str,
    vfs: Option<&str>,
    flags: OpenFlags,
    opts: DatabaseOpts,
) -> Result<(Arc<dyn IO>, Arc<Database>)> {
    let io = match vfs {
        Some(vfs) => Database::io_for_vfs(vfs)?,
        None => Database::io_for_path(path)?,
    };
    let db = open_database_with_io(io.clone(), path, flags, opts)?;
    Ok((io, db))
}

/// Opens a `GraphDialect` database synchronously on an existing IO backend.
pub fn open_database_with_io(
    io: Arc<dyn IO>,
    path: &str,
    flags: OpenFlags,
    opts: DatabaseOpts,
) -> Result<Arc<Database>> {
    let file = io.open_file(path, flags, true)?;
    let db_file = Arc::new(turso_core::storage::database::DatabaseFile::new(file));
    let options = OpenOptions::new(Arc::new(GraphDialect::default()))
        .storage(db_file)
        .flags(flags)
        .db_opts(opts);
    let mut state = OpenDatabaseState::default();
    loop {
        match open_database_async(
            &mut state,
            io.clone(),
            path,
            &options,
            ConnectOpts::new(SessionRole::Superuser),
        )? {
            IOResult::Done(db) => return Ok(db),
            IOResult::IO(completions) => completions.wait(io.as_ref())?,
        }
    }
}

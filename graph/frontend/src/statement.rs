//! `GraphStatement`: wraps `turso_core::Statement` with `Arc::ptr_eq` schema
//! freshness checks and a `DeferredExecution` multi-step runner mirroring
//! `postgres/frontend/statement.rs`.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;

use turso_ast as ast;
use turso_core::schema::Schema;
use turso_core::{Connection, Statement, StepResult, Value};

use crate::error::Result;
use crate::schema_state::SchemaState;

/// One compiled step inside a multi-step deferred execution pipeline
/// (`prereqs + main + postreqs`).
#[derive(Debug, Clone)]
pub enum DeferredStep {
    /// Compiled `turso_ast::Stmt` executed via `Connection::prepare_ast_stmt`.
    Ast(Box<ast::Stmt>),
    /// Internal SQLite helper executed via `Connection::prepare_internal`.
    InternalSql(String),
}

enum ExecutionKind {
    Single(Statement),
    Deferred {
        conn: Arc<Connection>,
        remaining: VecDeque<DeferredStep>,
        active: Option<Statement>,
        return_last_rows: bool,
    },
}

/// Prepared Cypher or graph-AST statement.
pub struct GraphStatement {
    kind: ExecutionKind,
    schema: Arc<Schema>,
    state: Arc<SchemaState>,
}

impl std::fmt::Debug for GraphStatement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind_name = match &self.kind {
            ExecutionKind::Single(_) => "Single",
            ExecutionKind::Deferred { .. } => "Deferred",
        };
        f.debug_struct("GraphStatement")
            .field("kind", &kind_name)
            .finish_non_exhaustive()
    }
}

impl GraphStatement {
    pub(crate) fn from_core(stmt: Statement, schema: Arc<Schema>, state: Arc<SchemaState>) -> Self {
        Self {
            kind: ExecutionKind::Single(stmt),
            schema,
            state,
        }
    }

    pub(crate) fn deferred(
        conn: Arc<Connection>,
        steps: Vec<DeferredStep>,
        schema: Arc<Schema>,
        state: Arc<SchemaState>,
    ) -> Self {
        Self {
            kind: ExecutionKind::Deferred {
                conn,
                remaining: steps.into(),
                active: None,
                return_last_rows: true,
            },
            schema,
            state,
        }
    }

    /// Returns whether the underlying `Schema` pointer matches the schema that
    /// this statement was compiled against.
    pub fn schema_matches(&self, current: &Arc<Schema>) -> bool {
        Arc::ptr_eq(&self.schema, current)
    }

    pub fn schema_state(&self) -> &Arc<SchemaState> {
        &self.state
    }

    /// Binds parameter `index` (1-based) on a single-statement execution.
    pub fn bind_at(&mut self, index: NonZeroUsize, value: Value) -> Result<()> {
        if let ExecutionKind::Single(stmt) = &mut self.kind {
            stmt.bind_at(index, value)?;
        }
        Ok(())
    }

    /// Executes the statement to completion and collects all result rows,
    /// preserving structured core constraint errors.
    pub fn run_collect_rows(&mut self) -> Result<Vec<Vec<Value>>> {
        match &mut self.kind {
            ExecutionKind::Single(stmt) => collect_stmt_rows(stmt),
            ExecutionKind::Deferred {
                conn,
                remaining,
                active,
                return_last_rows,
            } => {
                let mut last_rows = Vec::new();
                loop {
                    if active.is_none() {
                        let Some(next) = remaining.pop_front() else {
                            return Ok(last_rows);
                        };
                        let prepared = match next {
                            DeferredStep::Ast(ast_stmt) => conn.prepare_ast_stmt(*ast_stmt)?,
                            DeferredStep::InternalSql(sql) => conn.prepare_internal(&sql)?,
                        };
                        *active = Some(prepared);
                    }
                    let is_last = remaining.is_empty();
                    let stmt = active.as_mut().expect("active statement set");
                    if is_last && *return_last_rows {
                        last_rows = collect_stmt_rows(stmt)?;
                    } else {
                        drain_stmt(stmt)?;
                    }
                    *active = None;
                }
            }
        }
    }

    /// Executes the statement to completion and discards result rows.
    pub fn run_ignore_rows(&mut self) -> Result<()> {
        let _ = self.run_collect_rows()?;
        Ok(())
    }
}

fn collect_stmt_rows(stmt: &mut Statement) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    loop {
        match stmt.step_with_structured_errors()? {
            StepResult::Row => {
                let values = stmt
                    .row()
                    .expect("Row step has current row")
                    .get_values()
                    .cloned()
                    .collect();
                rows.push(values);
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => {
                stmt.get_pager().io.step()?;
            }
            StepResult::Done => return Ok(rows),
            StepResult::Interrupt => return Err(turso_core::LimboError::Interrupt.into()),
            StepResult::Busy => return Err(turso_core::LimboError::Busy.into()),
        }
    }
}

fn drain_stmt(stmt: &mut Statement) -> Result<()> {
    let _ = collect_stmt_rows(stmt)?;
    Ok(())
}

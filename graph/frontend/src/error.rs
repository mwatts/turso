//! Frontend errors and GQL/Cypher status mapping.

use thiserror::Error;
use turso_core::{DialectError, LimboError};

pub type Result<T> = std::result::Result<T, Error>;

/// Structured status code and message for Cypher/GQL errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorReport {
    pub code: &'static str,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

/// Canonical error type for the graph frontend.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Parse(#[from] turso_graph_cypher::ParseError),
    #[error(transparent)]
    Runtime(#[from] turso_graph_runtime::RuntimeError),
    #[error("{0}")]
    Catalog(String),
    #[error("{code}: {message}")]
    Cypher {
        code: &'static str,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
    },
    #[error(transparent)]
    Core(LimboError),
}

impl Error {
    pub fn catalog(message: impl Into<String>) -> Self {
        Self::Catalog(message.into())
    }

    pub fn cypher(code: &'static str, message: impl Into<String>) -> Self {
        Self::Cypher {
            code,
            message: message.into(),
            detail: None,
            hint: None,
        }
    }

    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::cypher(STATUS_FEATURE_NOT_SUPPORTED, message)
    }

    pub fn report(&self) -> ErrorReport {
        match self {
            Self::Parse(err) => ErrorReport {
                code: STATUS_SYNTAX_ERROR,
                message: err.to_string(),
                detail: None,
                hint: None,
            },
            Self::Runtime(err) => ErrorReport {
                code: STATUS_DATA_EXCEPTION,
                message: err.to_string(),
                detail: None,
                hint: None,
            },
            Self::Catalog(message) => ErrorReport {
                code: STATUS_CATALOG_ERROR,
                message: message.clone(),
                detail: None,
                hint: None,
            },
            Self::Cypher {
                code,
                message,
                detail,
                hint,
            } => ErrorReport {
                code,
                message: message.clone(),
                detail: detail.clone(),
                hint: hint.clone(),
            },
            Self::Core(err) => core_error_report(err),
        }
    }

    pub fn code(&self) -> &'static str {
        self.report().code
    }
}

impl From<LimboError> for Error {
    fn from(error: LimboError) -> Self {
        match error {
            LimboError::Dialect(dialect_error) => Self::Cypher {
                code: dialect_error.code,
                message: dialect_error.message,
                detail: dialect_error.detail,
                hint: dialect_error.hint,
            },
            other => Self::Core(other),
        }
    }
}

impl From<Box<LimboError>> for Error {
    fn from(error: Box<LimboError>) -> Self {
        Self::from(*error)
    }
}

/// Build a structured `LimboError::Dialect` for Cypher runtime failures.
pub(crate) fn cypher_limbo_error(code: &'static str, message: impl Into<String>) -> LimboError {
    LimboError::Dialect(Box::new(DialectError {
        code,
        message: message.into(),
        detail: None,
        hint: None,
    }))
}

pub const STATUS_SYNTAX_ERROR: &str = "42001";
pub const STATUS_DATA_EXCEPTION: &str = "22000";
pub const STATUS_DIVISION_BY_ZERO: &str = "22012";
pub const STATUS_CONSTRAINT_VIOLATION: &str = "23000";
pub const STATUS_CATALOG_ERROR: &str = "42P01";
pub const STATUS_FEATURE_NOT_SUPPORTED: &str = "0A000";
pub const STATUS_INTERNAL_ERROR: &str = "XX000";

fn core_error_report(err: &LimboError) -> ErrorReport {
    match err {
        LimboError::Dialect(dialect_error) => ErrorReport {
            code: dialect_error.code,
            message: dialect_error.message.clone(),
            detail: dialect_error.detail.clone(),
            hint: dialect_error.hint.clone(),
        },
        LimboError::Constraint(_) | LimboError::ConstraintViolation(_) => ErrorReport {
            code: STATUS_CONSTRAINT_VIOLATION,
            message: err.to_string(),
            detail: None,
            hint: None,
        },
        LimboError::ParseError(_) => ErrorReport {
            code: STATUS_SYNTAX_ERROR,
            message: err.to_string(),
            detail: None,
            hint: None,
        },
        LimboError::NotSupported(_) => ErrorReport {
            code: STATUS_FEATURE_NOT_SUPPORTED,
            message: err.to_string(),
            detail: None,
            hint: None,
        },
        _ => ErrorReport {
            code: STATUS_INTERNAL_ERROR,
            message: err.to_string(),
            detail: None,
            hint: None,
        },
    }
}

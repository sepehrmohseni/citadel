use std::fmt;

use serde::Serialize;

pub type Result<T> = std::result::Result<T, DbError>;

/// An error the database reported for a statement, with whatever detail it gave.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ServerError {
    pub message: String,
    /// SQLSTATE (PostgreSQL) or error number (MySQL).
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// 1-based character position in the statement that the error points at.
    pub position: Option<u32>,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("{0}")]
    Server(ServerError),
    #[error("the database needs a password")]
    NeedsPassword,
    #[error("the database rejected the login: {0}")]
    Auth(String),
    #[error("could not reach the database: {0}")]
    Connect(String),
    #[error("TLS: {0}")]
    Tls(String),
    #[error("the connection to the database was lost: {0}")]
    Closed(String),
    #[error("timed out after {0} s")]
    Timeout(u64),
    #[error("{0}")]
    Invalid(String),
}

impl DbError {
    /// Whether the connection is gone, so the next statement needs a new one.
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed(_))
    }
}

use std::fmt;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// The connection settings are invalid (bad URL, missing field...).
    #[error("invalid configuration: {0}")]
    Config(String),

    /// Could not establish or keep the connection to the server.
    #[error("connection failed: {0}")]
    Connect(String),

    /// The server rejected a query.
    #[error("{0}")]
    Query(QueryError),

    /// The query was cancelled by the user.
    #[error("query cancelled")]
    Cancelled,

    /// A grid save found the row changed or gone since it was loaded.
    #[error("{0}")]
    Conflict(String),

    /// The operation is not supported by this driver.
    #[error("not supported: {0}")]
    Unsupported(String),
}

/// Details of an error reported by the database server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub message: String,
    /// Vendor error code (SQLSTATE for PostgreSQL / MySQL).
    pub code: Option<String>,
    /// 1-based character offset into the query text, when the server reports it.
    pub position: Option<u32>,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl QueryError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            position: None,
            detail: None,
            hint: None,
        }
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = &self.code {
            write!(f, "[{code}] ")?;
        }
        f.write_str(&self.message)?;
        if let Some(detail) = &self.detail {
            write!(f, "\nDetail: {detail}")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, "\nHint: {hint}")?;
        }
        Ok(())
    }
}

use thiserror::Error;

/// Domain errors returned by syndicrate components.
#[derive(Debug, Error)]
pub enum SyndicrateError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("unsafe or disallowed URL: {0}")]
    UnsafeUrl(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("already exists: {0}")]
    Conflict(String),

    #[error("storage error: {0}")]
    Store(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("feed parse error: {0}")]
    Parse(String),

    #[error("provider unavailable: {0}")]
    ProviderUnavailable(String),

    #[error("response exceeded maximum size of {max_bytes} bytes")]
    ResponseTooLarge { max_bytes: usize },
}

pub type Result<T> = std::result::Result<T, SyndicrateError>;

impl From<rusqlite::Error> for SyndicrateError {
    fn from(err: rusqlite::Error) -> Self {
        match &err {
            rusqlite::Error::SqliteFailure(code, _)
                if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                SyndicrateError::Conflict("a record with that unique key already exists".into())
            }
            _ => SyndicrateError::Store(err.to_string()),
        }
    }
}

impl From<SyndicrateError> for rmcp::ErrorData {
    fn from(err: SyndicrateError) -> Self {
        match err {
            SyndicrateError::InvalidInput(msg) | SyndicrateError::UnsafeUrl(msg) => {
                rmcp::ErrorData::invalid_params(msg, None)
            }
            SyndicrateError::NotFound(msg) => rmcp::ErrorData::resource_not_found(msg, None),
            SyndicrateError::Conflict(msg) => rmcp::ErrorData::invalid_params(msg, None),
            other => rmcp::ErrorData::internal_error(other.to_string(), None),
        }
    }
}

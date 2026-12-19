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

    #[error("request cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, SyndicrateError>;

impl SyndicrateError {
    /// Stable, privacy-safe kind label for log fields; never includes the
    /// underlying message, which may embed a URL or query.
    pub fn error_kind(&self) -> &'static str {
        match self {
            SyndicrateError::InvalidInput(_) => "invalid_input",
            SyndicrateError::UnsafeUrl(_) => "unsafe_url",
            SyndicrateError::NotFound(_) => "not_found",
            SyndicrateError::Conflict(_) => "conflict",
            SyndicrateError::Store(_) => "store",
            SyndicrateError::Network(_) => "network",
            SyndicrateError::Parse(_) => "parse",
            SyndicrateError::ProviderUnavailable(_) => "provider_unavailable",
            SyndicrateError::ResponseTooLarge { .. } => "response_too_large",
            SyndicrateError::Cancelled => "cancelled",
        }
    }
}

impl From<rusqlite::Error> for SyndicrateError {
    fn from(err: rusqlite::Error) -> Self {
        match &err {
            rusqlite::Error::SqliteFailure(code, _)
                if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                SyndicrateError::Conflict("a record with that unique key already exists".into())
            }
            _ => SyndicrateError::Store(err.to_string()),
        }
    }
}

impl From<SyndicrateError> for rmcp::ErrorData {
    fn from(err: SyndicrateError) -> Self {
        let message = err.to_string();
        match err {
            SyndicrateError::InvalidInput(_)
            | SyndicrateError::UnsafeUrl(_)
            | SyndicrateError::Conflict(_) => rmcp::ErrorData::invalid_params(message, None),
            SyndicrateError::NotFound(_) => rmcp::ErrorData::resource_not_found(message, None),
            _ => rmcp::ErrorData::internal_error(message, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ErrorCode;

    #[test]
    fn mcp_error_data_preserves_not_found_context() {
        let err = rmcp::ErrorData::from(SyndicrateError::NotFound("feed 999999".into()));
        assert_eq!(err.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert!(
            err.message.contains("not found") && err.message.contains("feed 999999"),
            "expected 'not found' context and detail, got: {:?}",
            err.message
        );
        assert_eq!(err.message.as_ref(), "not found: feed 999999");
    }

    #[test]
    fn mcp_error_data_preserves_unsafe_url_context() {
        let err = rmcp::ErrorData::from(SyndicrateError::UnsafeUrl("local host blocked".into()));
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(
            err.message.contains("unsafe or disallowed URL")
                && err.message.contains("local host blocked"),
            "expected 'unsafe or disallowed URL' context and detail, got: {:?}",
            err.message
        );
        assert_eq!(
            err.message.as_ref(),
            "unsafe or disallowed URL: local host blocked"
        );
    }

    #[test]
    fn mcp_error_data_preserves_conflict_context() {
        let err = rmcp::ErrorData::from(SyndicrateError::Conflict(
            "feed URL is already subscribed".into(),
        ));
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(
            err.message.contains("already exists")
                && err.message.contains("feed URL is already subscribed"),
            "expected 'already exists' context and detail, got: {:?}",
            err.message
        );
        assert_eq!(
            err.message.as_ref(),
            "already exists: feed URL is already subscribed"
        );
    }

    #[test]
    fn mcp_error_data_preserves_invalid_input_context() {
        let err = rmcp::ErrorData::from(SyndicrateError::InvalidInput(
            "search query must not be empty".into(),
        ));
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(
            err.message.as_ref(),
            "invalid input: search query must not be empty"
        );
    }
}

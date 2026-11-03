use serde::Serialize;

/// Every failure carries a stable machine code, a human message without
/// secrets, and whether the same call may succeed if retried later.
/// Exit codes: 2 invalid input/config, 3 not found or clarification,
/// 4 dependency failure, 5 conflict/restriction, 6 rejected content,
/// 7 local storage/internal failure.
#[derive(Debug, Clone, Serialize)]
pub struct Error {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip)]
    pub exit: i32,
}
pub type Result<T> = std::result::Result<T, Error>;
impl Error {
    pub fn new(code: &str, message: impl Into<String>, exit: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            exit,
        }
    }
    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }
    /// A dependency could not be reached or answered with a transient failure.
    pub fn dependency(operation: &str) -> Self {
        Self::new(
            "dependency_unavailable",
            format!("{operation} failed; check credentials, connectivity and upstream status"),
            4,
        )
        .retryable()
    }
    /// A dependency answered, but not in the expected shape.
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new("invalid_upstream_response", message, 4)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message, 2)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message, 3)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new("conflict", message, 5)
    }
    /// Downloaded or listed content failed a safety or quality check.
    pub fn rejected(code: &str, message: impl Into<String>) -> Self {
        Self::new(code, message, 6)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal_error", message, 7)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(
            "io_error",
            format!("Local file operation failed ({:?})", e.kind()),
            7,
        )
    }
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::new(
            "database_error",
            "SQLite operation failed; check state directory permissions, disk capacity and schema",
            7,
        )
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::invalid("Invalid JSON or incompatible schema")
    }
}

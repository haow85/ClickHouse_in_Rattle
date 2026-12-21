//! Minimal error type shared by every module.

use std::fmt;

/// Error raised while parsing or executing a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbError {
    message: String,
}

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        DbError {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DbError {}

impl From<String> for DbError {
    fn from(message: String) -> Self {
        DbError { message }
    }
}

impl From<&str> for DbError {
    fn from(message: &str) -> Self {
        DbError::new(message)
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

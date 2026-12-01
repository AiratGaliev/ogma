use std::error::Error;
use std::fmt;

/// Deterministic failure returned by the Node compatibility boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeCompatError {
    code: &'static str,
    message: String,
}

impl NodeCompatError {
    /// Creates an error with a stable machine-readable code and diagnostic.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable diagnostic code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// Returns the human-readable diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for NodeCompatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl Error for NodeCompatError {}

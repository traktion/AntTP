use std::fmt::Debug;
use ant_core::data::error::Error;
use thiserror::Error;

#[derive(Error, Clone, Debug)]
pub enum CommandError {
    #[error("unrecoverable error: {0}")]
    Unrecoverable(String),
    #[error("recoverable error: {0}")]
    Recoverable(String),
    /// Paid for, or possibly paid for, but not stored. Not retried for now, but kept on disk so
    /// that it can be finished later without paying again.
    #[error("unresolved error: {0}")]
    Unresolved(String),
}

impl CommandError {
    /// Classifies an error raised before anything is paid. Transient network conditions are
    /// retried, as a retry cannot pay twice; anything else would fail the same way again.
    ///
    /// Must not be used once the payment journal holds a signed transaction, as the write may
    /// then have been paid for.
    pub fn before_payment(error: Error) -> Self {
        match error {
            Error::Network(_)
            | Error::Timeout(_)
            | Error::InsufficientPeers(_)
            | Error::CloseGroupShortfall(_)
            | Error::StorerUpdateRequired(_) => Self::Recoverable(error.to_string()),
            _ => Self::Unrecoverable(error.to_string()),
        }
    }
}

impl From<Error> for CommandError {
    fn from(value: Error) -> Self {
        Self::Unrecoverable(value.to_string())
    }
}

impl From<rmp_serde::encode::Error> for CommandError {
    fn from(value: rmp_serde::encode::Error) -> Self {
        Self::Unrecoverable(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_before_payment_retries_transient_errors() {
        for error in [
            Error::Network("down".to_string()),
            Error::Timeout("slow".to_string()),
            Error::InsufficientPeers("few".to_string()),
            Error::CloseGroupShortfall("churn".to_string()),
            Error::StorerUpdateRequired("old storer".to_string()),
        ] {
            assert!(matches!(CommandError::before_payment(error), CommandError::Recoverable(_)));
        }
    }

    #[test]
    fn test_before_payment_does_not_retry_permanent_errors() {
        for error in [
            Error::InvalidData("exists".to_string()),
            Error::PointerFinal("final".to_string()),
            Error::ClientUpdateRequired("upgrade".to_string()),
            Error::Payment("no funds".to_string()),
        ] {
            assert!(matches!(CommandError::before_payment(error), CommandError::Unrecoverable(_)));
        }
    }

    #[test]
    fn test_from_error_is_unrecoverable() {
        assert!(matches!(CommandError::from(Error::Network("down".to_string())), CommandError::Unrecoverable(_)));
    }
}

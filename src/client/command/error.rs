use std::fmt::Debug;
use ant_core::data::error::Error;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum CommandError {
    #[error("unrecoverable error: {0}")]
    Unrecoverable(String),
    #[error("recoverable error: {0}")]
    Recoverable(String),
}

impl CommandError {
    /// Classifies an error raised before anything is paid. Transient network conditions are
    /// retried, as a retry cannot pay twice; anything else would fail the same way again.
    ///
    /// Errors raised once payment may have started must not use this: they stay
    /// unrecoverable (see the `From` conversion), so a write is never paid for twice.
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

    /// Classifies an error from a call that pays (e.g. `pointer_put`, `chunk_put`). Its errors
    /// cannot be told apart by phase, so only a transient error that ant-core states was raised
    /// before paying is retried, e.g. too few close-group peers found to take the write. Anything
    /// else is not retried, so a write is never paid for twice; should ant-core's wording change,
    /// this falls back to not retrying.
    pub fn from_paid_call(error: Error) -> Self {
        let before_payment = |message: &str| message.contains("nothing was paid") || message.contains("before payment");
        match &error {
            Error::Network(message)
            | Error::Timeout(message)
            | Error::InsufficientPeers(message)
            | Error::CloseGroupShortfall(message) if before_payment(message) => Self::Recoverable(error.to_string()),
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
    fn test_from_paid_call_retries_only_refusals_before_payment() {
        for refused in [
            Error::CloseGroupShortfall("found 3 close-group peers for pointer abc, and a write needs 5; nothing was paid".to_string()),
            Error::InsufficientPeers("Witnessed close group lookup failed before payment for target abc: network error".to_string()),
        ] {
            assert!(matches!(CommandError::from_paid_call(refused), CommandError::Recoverable(_)));
        }
        for error in [
            Error::CloseGroupShortfall("stored on 2 of 5 peers".to_string()),
            Error::Network("down".to_string()),
            Error::Payment("no funds".to_string()),
            // permanent, even though raised before payment
            Error::ClientUpdateRequired("Settlement refusal corroborated by 3 distinct peers; aborting before payment".to_string()),
            Error::InvalidData("bound quote did not ship its commitment; the quote is dropped before payment".to_string()),
        ] {
            assert!(matches!(CommandError::from_paid_call(error), CommandError::Unrecoverable(_)));
        }
    }

    #[test]
    fn test_from_error_is_unrecoverable() {
        assert!(matches!(CommandError::from(Error::Network("down".to_string())), CommandError::Unrecoverable(_)));
    }
}

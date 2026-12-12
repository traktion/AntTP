use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use ant_core::data::{Client, Error, Pointer};
use evmlib::wallet::PayForQuotesError;
use log::{debug, info};
use crate::client::command::error::CommandError;

/// Pays for and stores a signed pointer in three steps, so the wallet is held only while paying:
///
/// 1. quote the pointer's state (no wallet lock, nothing paid: transient failures are retried)
/// 2. pay the quote under the wallet lock (failures are never retried, so nothing is paid twice)
/// 3. store the pointer with the paid proof (no wallet lock)
///
/// The paid record and its proof are kept until the store succeeds. If the store falls short
/// for a transient reason, the command is retried and the next attempt stores the same record
/// with the same proof, without signing or paying again.
#[derive(Default)]
pub struct PaidPointerWrite {
    paid: Mutex<Option<(Pointer, Vec<u8>)>>,
}

impl PaidPointerWrite {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores the pointer `sign` produces, paying for it first. If an earlier attempt already
    /// paid for a record whose store fell short, that record is stored instead: `sign` is not
    /// called and nothing is paid.
    pub async fn put<F, Fut>(&self, client: &Client, sign: F) -> Result<(), CommandError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Pointer, CommandError>>,
    {
        let paid = self.paid.lock().unwrap().clone();
        let (record, proof) = match paid {
            Some(paid) => {
                debug!("pointer [{}] already paid for, storing with the existing proof", hex::encode(paid.0.address()));
                paid
            }
            None => {
                let record = sign().await?;
                let proof = Self::pay(client, &record).await?;
                *self.paid.lock().unwrap() = Some((record.clone(), proof.clone()));
                (record, proof)
            }
        };

        match client.pointer_put_paid(&record, proof).await {
            Ok(_) => {
                debug!("pointer [{}] stored", hex::encode(record.address()));
                *self.paid.lock().unwrap() = None;
                Ok(())
            }
            Err(error) => {
                let error = Self::store_error(error);
                if matches!(error, CommandError::Unrecoverable(_)) {
                    *self.paid.lock().unwrap() = None;
                }
                Err(error)
            }
        }
    }

    /// Quotes the record's state, then pays the quote while holding the wallet lock.
    async fn pay(client: &Client, record: &Pointer) -> Result<Vec<u8>, CommandError> {
        let wallet = client.wallet()
            .ok_or_else(|| CommandError::Unrecoverable("wallet not configured: cannot pay for pointer".to_string()))?;

        // nothing is paid yet, so transient failures are retried
        let plan = client.prepare_pointer_payment(record).await.map_err(CommandError::before_payment)?;
        let quote_payments: Vec<_> = plan.payment.quotes.iter()
            .map(|quote| (quote.quote_hash, quote.rewards_address, quote.amount))
            .collect();

        // ant-core does not take the wallet lock when paying, so concurrent payments from other
        // lanes would read the same nonce. Only the on-chain payment is done under the lock.
        let transactions = {
            debug!("pointer [{}] waiting for the wallet to pay", hex::encode(record.address()));
            let _wallet_lock = wallet.lock().await;
            debug!("pointer [{}] paying", hex::encode(record.address()));
            wallet.pay_for_quotes(quote_payments).await
                .map_err(|PayForQuotesError(error, _)| CommandError::Unrecoverable(format!("pointer payment failed: {}", error)))?
                .0
        };
        info!("paid for pointer [{}] state [{}] ({} atto)", hex::encode(record.address()), hex::encode(record.state_id()), plan.payment.total_amount());

        let transactions: HashMap<_, _> = transactions.into_iter().collect();
        plan.proof(&transactions)
            .map_err(|error| CommandError::Unrecoverable(format!("cannot build pointer payment proof: {}", error)))
    }

    /// Classifies an error from storing an already paid record. A retry reuses the proof, so
    /// transient failures are retried; anything definite (e.g. the pointer moved past this
    /// state, or the payment was refused) would fail the same way again.
    fn store_error(error: Error) -> CommandError {
        match error {
            Error::Network(_)
            | Error::Timeout(_)
            | Error::InsufficientPeers(_)
            | Error::CloseGroupShortfall(_) => CommandError::Recoverable(error.to_string()),
            _ => CommandError::Unrecoverable(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_store_error_retries_transient_errors() {
        for error in [
            Error::Network("down".to_string()),
            Error::Timeout("slow".to_string()),
            Error::InsufficientPeers("few".to_string()),
            Error::CloseGroupShortfall("stored on 2 of 5 peers".to_string()),
        ] {
            assert!(matches!(PaidPointerWrite::store_error(error), CommandError::Recoverable(_)));
        }
    }

    #[test]
    fn test_store_error_does_not_retry_definite_errors() {
        for error in [
            Error::PointerFinal("final".to_string()),
            Error::PointerForked("forked".to_string()),
            Error::Payment("refused".to_string()),
            Error::InvalidData("bad".to_string()),
        ] {
            assert!(matches!(PaidPointerWrite::store_error(error), CommandError::Unrecoverable(_)));
        }
    }
}

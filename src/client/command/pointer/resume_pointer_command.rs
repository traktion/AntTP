use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{Client, Error, FinalityStatus, Pointer, PointerFinality, PointerTargetKind};
use async_trait::async_trait;
use indexmap::IndexMap;
use log::info;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::Command;
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;
use crate::client::write_queue::queue_store::{PointerAction, QueueStore, SavedCommand, SavedPointer};

/// Finishes a pointer write saved by an earlier run.
///
/// The secret key is not saved, so the record cannot be signed again to follow the network's current
/// state. If the pointer has moved on meanwhile, the write fails and must be sent again.
pub struct ResumePointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    action: PointerAction,
    record: Pointer,
    write: PaidPointerWrite,
}

impl ResumePointerCommand {
    pub fn new(id: u128, client_harness: Data<Mutex<ClientHarness>>, saved: SavedCommand, pointer: SavedPointer, queue_store: Arc<QueueStore>) -> Result<Self, String> {
        let record = Pointer::from_bytes(&pointer.record).map_err(|e| e.to_string())?;
        let action = pointer.action;
        Ok(Self { id, client_harness, action, record, write: PaidPointerWrite::resume(saved, pointer, queue_store) })
    }

    /// Checks that the network would still take the record, as signing it would have. Returns whether
    /// it is there already.
    async fn is_stored(&self, client: &Client) -> Result<bool, CommandError> {
        let address = self.record.address();
        let finality = client.pointer_finality(&address).await.map_err(CommandError::before_payment)?;
        let current = client.pointer_get(&address).await.map_err(CommandError::before_payment)?;
        // a payment may already have been made, so only give it up if the pointer has moved on
        let must_check_all = self.is_transfer() && !self.write.may_be_paid();
        let is_stored = check_state(self.action, &self.record, current.as_ref(), &finality, must_check_all)?;
        if !is_stored && must_check_all {
            let recipient = self.record.target().address;
            match client.pointer_controller(&recipient).await {
                Ok(controller) if recipient == address || controller.transfers.contains(&address) =>
                    return Err(CommandError::Unrecoverable("the pointer would be handed over to itself".to_string())),
                Ok(_) => {}
                // the recipient may still be replicating
                Err(Error::NotFound(reason)) => return Err(CommandError::Recoverable(reason)),
                Err(e) => return Err(CommandError::before_payment(e)),
            }
        }
        Ok(is_stored)
    }

    /// Whether nothing is left to do, given the outcome of [`Self::is_stored`]. A write that the pointer
    /// has moved past is given up, even if it is paid for, as it could undo a newer one.
    fn is_done(&self, is_stored: Result<bool, CommandError>) -> Result<bool, CommandError> {
        if matches!(is_stored, Err(CommandError::Unrecoverable(_))) {
            self.write.abandon();
        }
        // a paid record is stored again, which costs nothing, as too few peers may hold it
        Ok(is_stored? && !self.write.is_paid())
    }

    fn is_transfer(&self) -> bool {
        self.action == PointerAction::Finalize && self.record.target().kind() == Some(PointerTargetKind::Pointer)
    }
}

/// Whether the network already holds `record`, or an error if it would not take it, or if it would
/// replace a newer write: of two states with the same counter, the network keeps the one with the
/// smaller target, whichever was sent last.
///
/// `must_check_all` is for transfers, which cannot be taken back: every peer has to answer, as a
/// silent one may hold another final state.
fn check_state(action: PointerAction, record: &Pointer, current: Option<&Pointer>, finality: &PointerFinality, must_check_all: bool) -> Result<bool, CommandError> {
    let moved = |reason: &str| Err(CommandError::Unrecoverable(format!("the pointer {} since this write was queued: send it again if it is still wanted", reason)));
    match &finality.status {
        FinalityStatus::Open { .. } => {}
        FinalityStatus::Settling(state) | FinalityStatus::Final(state) | FinalityStatus::Unconfirmed(state)
            if state.state_id == record.state_id() => {}
        _ => return moved("was made final"),
    }
    match current {
        Some(current) if current.state_id() == record.state_id() => return Ok(true),
        Some(_) if action == PointerAction::Create => return moved("was created"),
        Some(current) if current.counter() >= record.counter() => return moved("was updated"),
        _ => {}
    }
    if must_check_all && finality.answered < finality.group {
        return Err(CommandError::Recoverable(format!("only {} of the pointer's {} closest peers answered", finality.answered, finality.group)));
    }
    Ok(false)
}

#[async_trait]
impl Command for ResumePointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let address_hex = hex::encode(self.record.address());
        if self.is_done(self.is_stored(&client).await)? {
            info!("pointer at address [{}] was stored before", address_hex);
            return Ok(());
        }
        self.write.put(&client, || async { Ok(self.record.clone()) }).await?;
        info!("pointer at address [{}] stored successfully after a restart", address_hex);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        self.record.state_id().to_vec()
    }

    fn id(&self) -> u128 {
        self.id
    }

    fn key(&self) -> Option<Vec<u8>> {
        Some(self.record.address().to_vec())
    }

    /// See `FinalizePointerCommand::depends_on`.
    fn depends_on(&self) -> Option<Vec<u8>> {
        self.is_transfer().then(|| self.record.target().address.to_vec())
    }

    fn needs(&self) -> Option<Vec<u8>> {
        if self.is_transfer() { None } else { self.write.target() }
    }

    fn may_be_paid(&self) -> bool {
        self.write.may_be_paid()
    }

    fn order(&self) -> u64 {
        self.write.order()
    }

    fn save(&self) -> io::Result<()> {
        self.write.save()
    }

    fn finished(&self, error: Option<&CommandError>) {
        self.write.finished(error);
    }

    /// The name of the command that was saved, so it is listed as before the restart.
    fn name(&self) -> String {
        match self.action {
            PointerAction::Create => "CreatePointerCommand",
            PointerAction::Update => "UpdatePointerCommand",
            PointerAction::Finalize => "FinalizePointerCommand",
        }.to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("address".to_string(), hex::encode(self.record.address()));
        properties.insert("target".to_string(), hex::encode(self.record.target().address));
        properties
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, FinalState, PointerTarget, FINAL_COUNTER};
    use clap::Parser;
    use crate::client::write_queue::payment_journal::tests::{plan, transaction};
    use crate::client::write_queue::queue_store::{PointerPayment, SavedWrite};
    use crate::config::anttp_config::AntTpConfig;

    /// The pointer's states at counters 0 and 1, and a final one.
    fn states() -> [Pointer; 3] {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        let target = |byte| PointerTarget::new(PointerTargetKind::Chunk, [byte; 32]);
        let first = Pointer::create(&secret_key, &owner, target(1)).unwrap();
        let second = first.update(&secret_key, target(2)).unwrap();
        [first, second, Pointer::sign(&secret_key, &owner, FINAL_COUNTER, target(3)).unwrap()]
    }

    fn finality(status: FinalityStatus, answered: usize) -> PointerFinality {
        PointerFinality { address: [0; 32], group: 7, answered, status }
    }

    fn open() -> PointerFinality {
        finality(FinalityStatus::Open { counter: None }, 7)
    }

    fn held_final(record: &Pointer) -> PointerFinality {
        let state = FinalState { state_id: record.state_id(), kind_tag: 0, target: [0; 32], holders: 1 };
        finality(FinalityStatus::Settling(state), 7)
    }

    #[test]
    fn test_record_that_is_already_stored_is_not_paid_for() {
        let [first, second, last] = states();
        assert!(check_state(PointerAction::Create, &first, Some(&first), &open(), false).unwrap());
        assert!(check_state(PointerAction::Update, &second, Some(&second), &open(), false).unwrap());
        assert!(check_state(PointerAction::Finalize, &last, Some(&last), &held_final(&last), false).unwrap());
    }

    #[test]
    fn test_record_that_follows_the_current_state_is_stored() {
        let [first, second, last] = states();
        assert!(!check_state(PointerAction::Create, &first, None, &open(), false).unwrap());
        assert!(!check_state(PointerAction::Update, &second, Some(&first), &open(), false).unwrap());
        assert!(!check_state(PointerAction::Finalize, &last, Some(&second), &open(), false).unwrap());
    }

    #[test]
    fn test_write_fails_if_the_pointer_moved_on() {
        let [first, second, last] = states();
        for (action, record, current, finality) in [
            (PointerAction::Create, &first, Some(&second), open()),
            (PointerAction::Update, &first, Some(&second), open()),
            // even if only one peer holds the final state
            (PointerAction::Update, &second, Some(&first), held_final(&last)),
        ] {
            assert!(matches!(check_state(action, record, current, &finality, false), Err(CommandError::Unrecoverable(_))));
        }
    }

    #[test]
    fn test_write_does_not_compete_with_another_at_the_same_counter() {
        let (_, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        let [first, stored, _] = states();
        // its smaller target would win, although it is older
        let older = first.update(&secret_key, PointerTarget::new(PointerTargetKind::Chunk, [0; 32])).unwrap();
        assert!(older.replaces(&stored));
        assert!(matches!(check_state(PointerAction::Update, &older, Some(&stored), &open(), false), Err(CommandError::Unrecoverable(_))));
    }

    #[test]
    fn test_only_a_transfer_needs_every_peer_to_answer() {
        let [first, _, last] = states();
        let partial = finality(FinalityStatus::Open { counter: None }, 6);
        assert!(matches!(check_state(PointerAction::Finalize, &last, Some(&first), &partial, true), Err(CommandError::Recoverable(_))));
        assert!(!check_state(PointerAction::Finalize, &last, Some(&first), &partial, false).unwrap());
    }

    #[test]
    fn test_paid_write_is_given_up_only_if_the_pointer_moved_on() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        let harness = Data::new(Mutex::new(ClientHarness::new(evmlib::Network::ArbitrumOne, config, store.clone())));
        let [first, _, _] = states();
        let plan = plan(first.state_id(), std::time::SystemTime::now());
        let payment = Some(PointerPayment { plan, transaction: Some(transaction(1)), proof: Some(vec![1]) });
        let pointer = SavedPointer { action: PointerAction::Update, record: first.to_bytes(), payment };
        let saved = SavedCommand::new(1, SavedWrite::Pointer(pointer.clone()));
        let command = ResumePointerCommand::new(1, harness, saved, pointer, store.clone()).unwrap();
        command.save().unwrap();

        assert!(!command.is_done(Ok(false)).unwrap());
        assert!(!command.is_done(Ok(true)).unwrap(), "may be held by too few peers");
        let error = command.is_done(Err(CommandError::Recoverable("offline".to_string()))).unwrap_err();
        command.finished(Some(&error));
        assert_eq!(store.commands().len(), 1);

        let error = command.is_done(Err(CommandError::Unrecoverable("moved on".to_string()))).unwrap_err();
        command.finished(Some(&error));
        assert!(store.commands().is_empty());
    }
}

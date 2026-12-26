use std::future::Future;
use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{Client, Error, FinalityStatus, Pointer, PointerFinality, PointerTargetKind, XorName};
use async_trait::async_trait;
use log::info;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::CommandPayload;
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;
use crate::client::write_queue::queue_store::{PointerAction, QueueStore, SavedCommand, SavedPointer};

/// The most pointers that ant-core follows to resolve one, which it does not export.
const MAX_POINTER_RESOLVE_DEPTH: usize = 16;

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

    /// Whether nothing is left to do, given the outcome of [`is_stored`]. A write that the pointer
    /// has moved past is given up, even if it is paid for, as it could undo a newer one.
    fn is_done(&self, is_stored: Result<bool, CommandError>) -> Result<bool, CommandError> {
        if matches!(is_stored, Err(CommandError::Unrecoverable(_))) {
            self.write.abandon();
        }
        // a paid record is stored again, which costs nothing, as too few peers may hold it
        Ok(is_stored? && !self.write.is_paid())
    }
}

/// Checks that the network would still take the record of a pointer write. Returns whether it is there
/// already. See [`check_state`] for `must_check_all`.
pub(super) async fn is_stored(client: &Client, action: PointerAction, record: &Pointer, must_check_all: bool) -> Result<bool, CommandError> {
    let address = record.address();
    let finality = client.pointer_finality(&address).await.map_err(lookup_error)?;
    let current = client.pointer_get(&address).await.map_err(lookup_error)?;
    check_state(action, record, current.as_ref(), &finality, must_check_all)
}

/// Classifies an error from looking up a pointer that is to be written. The write may be paid for, so
/// it is only given up if the pointer can never take it.
fn lookup_error(error: Error) -> CommandError {
    match error {
        Error::PointerFinal(_) | Error::PointerForked(_) => CommandError::Unrecoverable(error.to_string()),
        _ => CommandError::Recoverable(error.to_string()),
    }
}

/// Checks that the pointer at `address` can be handed over to the one at `recipient`: it must be on
/// the network, and must not lead back.
pub(super) async fn check_recipient(client: &Client, address: &XorName, recipient: &XorName) -> Result<(), CommandError> {
    check_chain(address, recipient, |at| async move { client.pointer_get(&at).await }).await
}

/// Follows the pointers from `recipient` on, including those that can still change, as ant-core does
/// when it signs a transfer. The transfer may be paid for, so a failed lookup doesn't give it up.
async fn check_chain<F, Fut>(address: &XorName, recipient: &XorName, get: F) -> Result<(), CommandError>
where
    F: Fn(XorName) -> Fut,
    Fut: Future<Output = Result<Option<Pointer>, Error>>,
{
    let mut at = *recipient;
    // a reader starts at `address`, which takes up one hop
    for _ in 1..MAX_POINTER_RESOLVE_DEPTH {
        if at == *address {
            return Err(CommandError::Unrecoverable("the pointer would lead back to itself".to_string()));
        }
        match get(at).await.map_err(|e| CommandError::Recoverable(e.to_string()))? {
            Some(pointer) if pointer.target().kind() == Some(PointerTargetKind::Pointer) => at = pointer.target().address,
            // it may still be replicating
            None if at == *recipient => return Err(CommandError::Recoverable(format!("no pointer at [{}]", hex::encode(at)))),
            _ => return Ok(()),
        }
    }
    Err(CommandError::Unrecoverable("the pointer would lead through too many others to be resolved".to_string()))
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
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let address_hex = hex::encode(self.record.address());
        // a payment may already have been made, so only give it up if the pointer has moved on
        let must_check_all = self.record.transferred_to().is_some() && !self.write.may_be_paid();
        if self.is_done(is_stored(&client, self.action, &self.record, must_check_all).await)? {
            info!("pointer at address [{}] was stored before", address_hex);
            return Ok(());
        }
        self.write.put(ctx, &client, || async { Ok(self.record.clone()) }).await?;
        info!("pointer at address [{}] stored successfully after a restart", address_hex);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        self.record.state_id().to_vec()
    }

    fn id(&self) -> u128 {
        self.id
    }

    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(self.record.address().to_vec())
    }

    fn save(&self) -> io::Result<()> {
        self.write.save()
    }

    fn may_be_paid(&self) -> bool {
        self.write.may_be_paid()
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

    fn payload(&self) -> CommandPayload {
        CommandPayload {
            address: Some(hex::encode(self.record.address())),
            target: Some(hex::encode(self.record.target().address)),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, FinalState, PointerTarget, FINAL_COUNTER};
    use clap::Parser;
    use crate::client::write_queue::payment_journal::tests::plan;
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

    /// The outcome of handing pointer 1 over to pointer 2, where each of `links` is a pointer that
    /// leads to another, or to a chunk if there is none. Only those in `finals` can't change any more.
    async fn chain_outcome(links: &[(u8, Option<u8>)], finals: &[u8]) -> Result<(), CommandError> {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        check_chain(&[1; 32], &[2; 32], |at| {
            let pointer = links.iter().find(|(from, _)| [*from; 32] == at).map(|(from, to)| {
                let target = match to {
                    Some(to) => PointerTarget::new(PointerTargetKind::Pointer, [*to; 32]),
                    None => PointerTarget::new(PointerTargetKind::Chunk, [0; 32]),
                };
                Pointer::sign(&secret_key, &owner, if finals.contains(from) { FINAL_COUNTER } else { 0 }, target).unwrap()
            });
            async move { Ok(pointer) }
        }).await
    }

    #[tokio::test]
    async fn test_recipient_must_exist_and_not_lead_back() {
        assert!(chain_outcome(&[(2, None)], &[]).await.is_ok());
        assert!(chain_outcome(&[(2, Some(3)), (3, None)], &[2]).await.is_ok());
        // it may still be replicating
        assert!(matches!(chain_outcome(&[], &[]).await, Err(CommandError::Recoverable(_))));
        // whether or not the pointers on the way can still change
        for finals in [&[][..], &[2], &[2, 3]] {
            for links in [&[(2, Some(1))][..], &[(2, Some(3)), (3, Some(1))]] {
                assert!(matches!(chain_outcome(links, finals).await, Err(CommandError::Unrecoverable(_))), "{:?} {:?}", links, finals);
            }
        }
        assert!(matches!(check_chain(&[1; 32], &[1; 32], |_| async { Ok(None) }).await, Err(CommandError::Unrecoverable(_))));
    }

    #[tokio::test]
    async fn test_recipient_must_be_close_enough_to_resolve() {
        let chain = |hops: usize| (0..hops as u8).map(|i| (i + 2, (i as usize + 1 < hops).then_some(i + 3))).collect::<Vec<_>>();
        assert!(chain_outcome(&chain(MAX_POINTER_RESOLVE_DEPTH - 1), &[]).await.is_ok());
        assert!(matches!(chain_outcome(&chain(MAX_POINTER_RESOLVE_DEPTH), &[]).await, Err(CommandError::Unrecoverable(_))));
    }

    #[tokio::test]
    async fn test_failed_lookup_does_not_give_up_a_payment() {
        for error in [Error::Protocol, Error::PointerForked, Error::Network] {
            let outcome = check_chain(&[1; 32], &[2; 32], |_| async move { Err(error("no peer answered".to_string())) }).await;
            assert!(matches!(outcome, Err(CommandError::Recoverable(_))));
        }
        assert!(matches!(lookup_error(Error::Protocol("no peer answered".to_string())), CommandError::Recoverable(_)));
        // the pointer to be written can't take the record any more
        assert!(matches!(lookup_error(Error::PointerForked(String::new())), CommandError::Unrecoverable(_)));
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
        let payment = Some(PointerPayment { plan, proof: Some(vec![1]) });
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

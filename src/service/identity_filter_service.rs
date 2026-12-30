//! Leaves out signed content by whether the user knows its signer, or has blocked them (#363).
//!
//! `not-blocked` only looks at who the content says signed it. A false claim gains nothing: it only
//! hides the content of whoever makes it. So nothing is verified, and as earlier documents of an
//! identity never change, each signer is looked up once. `known` must not trust a claim, so the
//! signature and the chain of the signer are verified too, whether or not the request asks for that.
//!
//! It is a preference, not a security barrier: an app can ask for `all`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use actix_web::HttpRequest;
use actix_web::web::Data;
use log::{debug, info};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;
use crate::admin::contact::{Contacts, ContactState};
use crate::controller::StoreType;
use crate::error::GetError;
use crate::error::identity_error::IdentityError;
use crate::model::identity::parse_address;
use crate::model::pnr::ZoneSignature;
use crate::service::crypto_service::Verified;
use crate::service::identity_service::{IdentityService, KeyStatus};

pub const IDENTITY_FILTER_HEADER: &str = "x-identity-filter";
/// Response header saying why content was refused, as a `HEAD` has no body to say it in.
pub const REFUSED_HEADER: &str = "x-identity-filter-reason";

/// Longest that requests wait for the lookup of a signer, from when it started. It carries on after that.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a signer that can't be found, or not yet, isn't looked up again for.
const RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_REMEMBERED: usize = 10_000;

/// Which signed content to return. Content that isn't signed is always returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdentityFilter {
    /// Only that of identities the user knows, and their own
    Known,
    #[default]
    NotBlocked,
    All,
}

impl IdentityFilter {
    /// Reads `x-identity-filter`, or `identity_filter` over gRPC and MCP. An empty one is treated as
    /// not sent.
    pub fn parse(filter: Option<&str>) -> Result<Self, GetError> {
        match filter.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "" => Ok(Self::default()),
            "known" => Ok(Self::Known),
            "not-blocked" => Ok(Self::NotBlocked),
            "all" => Ok(Self::All),
            other => Err(GetError::InvalidIdentityFilter(format!("[{}] is not known, not-blocked or all", other))),
        }
    }

    pub fn of_request(request: &HttpRequest) -> Result<Self, GetError> {
        let filter = request.headers().get(IDENTITY_FILTER_HEADER).map(|header| header.to_str()).transpose()
            .map_err(|_| GetError::InvalidIdentityFilter(format!("{} must be known, not-blocked or all", IDENTITY_FILTER_HEADER)))?;
        Self::parse(filter)
    }
}

/// Why content was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Refusal {
    /// The user has blocked a signer
    Blocked,
    /// A signer is not one that the user knows
    Unknown,
    /// The signature is not valid, or the content is not what was signed
    Unverified,
    /// A signature could not be checked, or not in time. It may be later
    Unresolved,
}

impl Refusal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
            Self::Unverified => "unverified",
            Self::Unresolved => "unresolved",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The signature of a PNR zone that led to some content.
#[derive(Clone, Debug)]
pub struct ZoneSigner {
    pub signature: Arc<ZoneSignature>,
    /// Pointer that the name of the zone is derived to, which the zone must be signed for
    pub resolver_address: String,
}

/// The signature of the data at an address.
#[derive(Clone, Debug, PartialEq)]
pub struct DataSigner {
    /// Address of the signer's identity document. A key without one is of no identity
    pub document: Option<String>,
    pub signature: String,
    /// Address that was signed, as hex. Nothing can be verified without it
    pub signed_address: Option<String>,
}

/// The first document of the identity of a document.
#[derive(Clone)]
enum FirstDocument {
    Found(String),
    /// Since when
    NotFound(Instant),
    /// Being looked up since then. The receiver is given it if it is found, and closed if it isn't
    Pending(Instant, watch::Receiver<Option<String>>),
}

type FirstDocuments = Arc<Mutex<HashMap<String, FirstDocument>>>;

#[derive(Clone)]
pub struct IdentityFilterService {
    contacts: Arc<Contacts>,
    identity_service: Data<IdentityService>,
    /// Longest that a request takes to verify signatures, with `known`
    verify_timeout: Duration,
    first_documents: FirstDocuments,
}

impl IdentityFilterService {
    pub fn new(contacts: Arc<Contacts>, identity_service: Data<IdentityService>, verify_timeout: Duration) -> Self {
        Self { contacts, identity_service, verify_timeout, first_documents: FirstDocuments::default() }
    }

    /// A service for a user with no contacts, who hasn't blocked anyone.
    #[cfg(test)]
    pub fn without_contacts(identity_service: Data<IdentityService>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let contacts = Contacts::open(crate::admin::contact::ContactFile::new(directory.path().join("contacts.json"))).unwrap();
        Self::new(Arc::new(contacts), identity_service, Duration::from_secs(5))
    }

    /// Whether the filter could refuse anything, so that signers have to be found.
    pub fn is_filtering(&self, filter: IdentityFilter) -> bool {
        match filter {
            IdentityFilter::Known => true,
            IdentityFilter::NotBlocked => self.contacts.has_blocked(),
            IdentityFilter::All => false,
        }
    }

    /// When a request that arrived now has to be done verifying signatures. Every check of a request
    /// shares it, so that several signers don't take several times as long.
    pub fn deadline(&self) -> Instant {
        Instant::now() + self.verify_timeout
    }

    /// Refuses what a signed zone holds, or leads to, unless the filter lets its signer through.
    pub async fn check_zone(&self, filter: IdentityFilter, zone: &ZoneSigner, store_type: StoreType, deadline: Instant) -> Result<(), GetError> {
        let document = zone.signature.signer.as_str();
        self.check(filter, Some(document), store_type.clone(), deadline, async {
            if !zone.signature.resolver_address.eq_ignore_ascii_case(&zone.resolver_address) {
                return Err(Refusal::Unverified);
            }
            let checked = self.identity_service
                .verify_signed_by_document(document, store_type, |public_key| zone.signature.is_signed_by(public_key)).await;
            identity_of(checked.verified, checked.identity.and_then(|identity| identity.identity), checked.key_status)
        }).await
    }

    /// Refuses signed data unless the filter lets its signer through. For a file in an archive,
    /// whether its content is what was signed has to be checked as well, with `known`.
    pub async fn check_data(&self, filter: IdentityFilter, signer: &DataSigner, store_type: StoreType, deadline: Instant) -> Result<(), GetError> {
        self.check(filter, signer.document.as_deref(), store_type.clone(), deadline, async {
            let Some(document) = &signer.document else { return Err(Refusal::Unknown) };
            let Some(signed_address) = &signer.signed_address else { return Err(Refusal::Unverified) };
            let checked = self.identity_service.verify_declared(document, None, &signer.signature, signed_address, store_type).await;
            identity_of(checked.verified.unwrap_or(Verified::False), checked.identity, checked.key_status.unwrap_or(KeyStatus::Unresolved))
        }).await
    }

    /// `verified_identity` verifies the signature, and gives the identity that made it. Only `known` is
    /// refused at the deadline.
    async fn check(&self, filter: IdentityFilter, document: Option<&str>, store_type: StoreType, deadline: Instant,
                   verified_identity: impl Future<Output = Result<String, Refusal>>) -> Result<(), GetError> {
        if !self.is_filtering(filter) {
            return Ok(());
        }
        let is_known = filter == IdentityFilter::Known;
        let checked = async {
            if let Some(document) = document && self.contacts.has_blocked() && self.is_blocked(document).await {
                return Err(Refusal::Blocked);
            }
            if is_known { self.check_known(&verified_identity.await?, store_type).await } else { Ok(()) }
        };
        let checked = if is_known {
            tokio::time::timeout_at(deadline, checked).await.unwrap_or(Err(Refusal::Unresolved))
        } else {
            checked.await
        };
        checked.map_err(|refusal| {
            info!("Refused content signed by [{}]: {}", document.unwrap_or("a key without an identity"), refusal);
            GetError::IdentityRefused(refusal)
        })
    }

    async fn check_known(&self, identity: &str, store_type: StoreType) -> Result<(), Refusal> {
        match self.contacts.state(identity) {
            Some(ContactState::Known) => return Ok(()),
            Some(ContactState::Blocked) => return Err(Refusal::Blocked),
            None => {}
        }
        match self.identity_service.get_app_identity(store_type).await {
            Ok(own) if own.identity.as_deref() == Some(identity) => Ok(()),
            Err(IdentityError::Unresolved(_) | IdentityError::NetworkOffline(_)) => Err(Refusal::Unresolved),
            _ => Err(Refusal::Unknown),
        }
    }

    /// Whether the document is of a blocked identity. It isn't if its identity can't be found.
    async fn is_blocked(&self, document: &str) -> bool {
        let Ok(document) = parse_address(document).map(hex::encode) else { return false };
        let is_blocked = |identity: &str| self.contacts.state(identity) == Some(ContactState::Blocked);
        // first, as it needs no lookup
        is_blocked(&document) || self.first_document(document).await.is_some_and(|identity| is_blocked(&identity))
    }

    /// Requests for the same document share a lookup.
    async fn first_document(&self, document: String) -> Option<String> {
        let (started, mut found) = {
            let mut remembered = self.first_documents.lock().unwrap();
            match remembered.get(&document) {
                Some(FirstDocument::Found(first)) => return Some(first.clone()),
                Some(FirstDocument::NotFound(since)) if since.elapsed() < RETRY_AFTER => return None,
                Some(FirstDocument::Pending(started, found)) if started.elapsed() < RETRY_AFTER => (*started, found.clone()),
                _ => {
                    let (started, found) = (Instant::now(), self.start_lookup(document.clone()));
                    remember(&mut remembered, document, FirstDocument::Pending(started, found.clone()));
                    (started, found)
                }
            }
        };
        if tokio::time::timeout_at(started + LOOKUP_TIMEOUT, found.wait_for(Option::is_some)).await.is_err() {
            debug!("time limit reached while finding the identity of a signer");
        }
        let first = found.borrow().clone();
        first
    }

    /// Looks up the first document in a task of its own, so that it is remembered even if no request
    /// waits for it.
    fn start_lookup(&self, document: String) -> watch::Receiver<Option<String>> {
        let (sender, receiver) = watch::channel(None);
        let (identity_service, first_documents) = (self.identity_service.clone(), self.first_documents.clone());
        tokio::spawn(async move {
            let first = identity_service.find_first_document(&document).await;
            let result = first.clone().map_or_else(|| FirstDocument::NotFound(Instant::now()), FirstDocument::Found);
            remember(&mut first_documents.lock().unwrap(), document, result);
            sender.send_replace(first);
        });
        receiver
    }
}

/// One that was found never changes, so a lookup that failed doesn't replace it.
fn remember(remembered: &mut HashMap<String, FirstDocument>, document: String, first: FirstDocument) {
    if matches!(remembered.get(&document), Some(FirstDocument::Found(_))) {
        return;
    }
    if remembered.len() >= MAX_REMEMBERED {
        remembered.clear();
    }
    remembered.insert(document, first);
}

/// The identity that made a signature, if it is verified.
fn identity_of(verified: Verified, identity: Option<String>, key_status: KeyStatus) -> Result<String, Refusal> {
    match (verified, identity) {
        (Verified::True, Some(identity)) => Ok(identity),
        (Verified::Pending, _) | (_, None) if key_status == KeyStatus::Unresolved => Err(Refusal::Unresolved),
        _ => Err(Refusal::Unverified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, MlDsaSecretKey};
    use crate::admin::contact::{ContactFile, ContactService, NewContact};
    use crate::config::anttp_config::AntTpConfig;
    use crate::service::identity_service::tests::{with_seed, Store};
    use IdentityFilter::{All, Known, NotBlocked};

    const ALICE: &str = "the first seed of alice in the filter tests";
    const ALICE_NEXT: &str = "the second seed of alice in the filter tests";
    const ME: &str = "my own seed in the filter tests";
    const DATA: [u8; 32] = [7; 32];

    struct User {
        store: Store,
        contacts: ContactService,
        filter: IdentityFilterService,
        _directory: tempfile::TempDir,
    }

    impl User {
        fn new() -> Self {
            let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
            let contacts = Arc::new(Contacts::open(ContactFile::new(directory.path().join("contacts.json"))).unwrap());
            let filter = IdentityFilterService::new(contacts.clone(), Data::new(store.service(ME)), Duration::from_secs(5));
            User { contacts: ContactService::new(contacts, store.service(ME)), store, filter, _directory: directory }
        }

        async fn identity(&self, seed: &str, next: &str) -> String {
            self.store.service(seed).create_identity(with_seed(next), StoreType::Network).await.unwrap().document
        }

        async fn add(&self, address: &str, state: ContactState) {
            self.contacts.add(NewContact { address: address.to_string(), nickname: Some("alice".to_string()), state, notes: None }).await.unwrap();
        }

        async fn check(&self, filter: IdentityFilter, signer: &DataSigner) -> Option<Refusal> {
            match self.filter.check_data(filter, signer, StoreType::Network, self.filter.deadline()).await {
                Ok(()) => None,
                Err(GetError::IdentityRefused(refusal)) => Some(refusal),
                Err(e) => panic!("{}", e),
            }
        }
    }

    fn signed(seed: &str, document: &str) -> DataSigner {
        let secret_key: MlDsaSecretKey = ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_app_seed(seed)).1;
        DataSigner {
            document: Some(document.to_string()), signature: hex::encode(ml_dsa_65().sign(&secret_key, &DATA).unwrap().to_bytes()),
            signed_address: Some(hex::encode(DATA)),
        }
    }

    #[test]
    fn test_parse_filter() {
        for (value, expected) in [(None, NotBlocked), (Some(" "), NotBlocked), (Some("not-blocked"), NotBlocked), (Some(" Known "), Known), (Some("ALL"), All)] {
            assert_eq!(IdentityFilter::parse(value).unwrap(), expected, "{:?}", value);
        }
        assert!(matches!(IdentityFilter::parse(Some("blocked")), Err(GetError::InvalidIdentityFilter(_))));
    }

    #[tokio::test]
    async fn test_filters_by_the_state_of_the_signer() {
        let user = User::new();
        let alice = signed(ALICE, &user.identity(ALICE, ALICE_NEXT).await);
        assert_eq!((user.check(NotBlocked, &alice).await, user.check(Known, &alice).await, user.check(All, &alice).await), (None, Some(Refusal::Unknown), None));

        user.add(alice.document.as_ref().unwrap(), ContactState::Known).await;
        assert_eq!((user.check(NotBlocked, &alice).await, user.check(Known, &alice).await), (None, None));
        // a claim to be someone known isn't enough
        let forged = signed(ME, alice.document.as_ref().unwrap());
        assert_eq!((user.check(NotBlocked, &forged).await, user.check(Known, &forged).await), (None, Some(Refusal::Unverified)));

        user.contacts.remove(alice.document.as_ref().unwrap()).unwrap();
        user.add(alice.document.as_ref().unwrap(), ContactState::Blocked).await;
        assert_eq!((user.check(NotBlocked, &alice).await, user.check(Known, &alice).await, user.check(All, &alice).await), (Some(Refusal::Blocked), Some(Refusal::Blocked), None));
        // nor does a signature that isn't valid get around being blocked
        assert_eq!(user.check(NotBlocked, &forged).await, Some(Refusal::Blocked));
    }

    #[tokio::test]
    async fn test_own_identity_is_known_and_keys_without_one_are_not() {
        let user = User::new();
        let mine = signed(ME, &user.identity(ME, ALICE_NEXT).await);
        assert_eq!(user.check(Known, &mine).await, None);
        let without_identity = DataSigner { document: None, ..mine.clone() };
        assert_eq!((user.check(Known, &without_identity).await, user.check(NotBlocked, &without_identity).await), (Some(Refusal::Unknown), None));
        assert_eq!(user.check(Known, &DataSigner { signed_address: None, ..mine }).await, Some(Refusal::Unverified));
    }

    #[tokio::test]
    async fn test_block_covers_later_keys_without_looking_up_pointers() {
        let user = User::new();
        let d0 = user.identity(ALICE, ALICE_NEXT).await;
        user.add(&d0, ContactState::Blocked).await;
        let d1 = user.store.service(ALICE_NEXT).rotate_identity(d0, with_seed("the third seed of alice in the filter tests"), StoreType::Network).await.unwrap().document;
        *user.store.failing.lock().unwrap() = true;
        assert_eq!(user.check(NotBlocked, &signed(ALICE_NEXT, &d1.to_uppercase())).await, Some(Refusal::Blocked));
        assert_eq!(user.filter.first_documents.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_signers_that_cannot_be_found() {
        let user = User::new();
        let alice = user.identity(ALICE, ALICE_NEXT).await;
        user.add(&alice, ContactState::Known).await;
        // someone is blocked, so signers are looked up
        let bob = user.identity("the first seed of bob in the filter tests", "the next seed of bob in the filter tests").await;
        user.add(&bob, ContactState::Blocked).await;
        for document in ["ab".repeat(32), "not an address".to_string()] {
            let missing = signed(ALICE, &document);
            assert_eq!((user.check(NotBlocked, &missing).await, user.check(Known, &missing).await), (None, Some(Refusal::Unresolved)), "{}", document);
        }
        // the key may have been marked as compromised since
        *user.store.failing.lock().unwrap() = true;
        assert_eq!(user.check(Known, &signed(ALICE, &alice)).await, Some(Refusal::Unresolved));
    }

    /// Makes the lookup of a document one that started `age` ago, and hasn't finished. Returns its sender.
    fn set_pending(user: &User, document: &str, age: Duration) -> watch::Sender<Option<String>> {
        let (sender, receiver) = watch::channel(None);
        user.filter.first_documents.lock().unwrap().insert(document.to_string(), FirstDocument::Pending(Instant::now() - age, receiver));
        sender
    }

    #[tokio::test(start_paused = true)]
    async fn test_requests_share_the_wait_for_a_slow_lookup() {
        tokio::time::advance(RETRY_AFTER * 2).await;
        let user = User::new();
        let d0 = user.identity(ALICE, ALICE_NEXT).await;
        let missing = "ab".repeat(32);
        let sender = set_pending(&user, &missing, Duration::from_secs(2));
        let started = Instant::now();
        let first = || user.filter.first_document(missing.clone());
        assert_eq!(tokio::join!(first(), first()), (None, None));
        assert_eq!(started.elapsed().as_secs(), 3, "only for what is left of the time limit");
        assert_eq!((first().await, started.elapsed().as_secs()), (None, 3), "later requests don't wait again");
        // once it is found, it is used
        sender.send_replace(Some(d0.clone()));
        assert_eq!(first().await, Some(d0.clone()));

        // one that never finishes is started again
        let _sender = set_pending(&user, &d0, RETRY_AFTER);
        assert_eq!(user.filter.first_document(d0.clone()).await, Some(d0));
    }

    #[tokio::test]
    async fn test_failed_lookup_does_not_replace_a_document_that_was_found() {
        let mut remembered = HashMap::new();
        for first in [FirstDocument::NotFound(Instant::now()), FirstDocument::Found("first".to_string()), FirstDocument::NotFound(Instant::now())] {
            remember(&mut remembered, "document".to_string(), first);
        }
        assert!(matches!(&remembered["document"], FirstDocument::Found(first) if first == "first"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_known_is_refused_at_the_deadline_of_the_request() {
        tokio::time::advance(RETRY_AFTER).await;
        let user = User::new();
        let alice = signed(ALICE, &user.identity(ALICE, ALICE_NEXT).await);
        user.add(&user.identity(ME, "the next seed of mine in the filter tests").await, ContactState::Blocked).await;
        let _sender = set_pending(&user, alice.document.as_ref().unwrap(), Duration::ZERO);
        let (started, deadline) = (Instant::now(), Instant::now() + Duration::from_secs(2));
        // two signers don't take twice as long
        for _ in 0..2 {
            let refused = user.filter.check_data(Known, &alice, StoreType::Network, deadline).await;
            assert!(matches!(refused, Err(GetError::IdentityRefused(Refusal::Unresolved))));
        }
        assert_eq!(started.elapsed().as_secs(), 2);
    }
}

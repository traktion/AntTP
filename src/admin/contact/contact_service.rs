use std::sync::Arc;
use std::time::Duration;
use futures_util::StreamExt;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use crate::admin::contact::contacts::{canonical_address, check, now};
use crate::admin::contact::{Contact, ContactDetails, ContactError, ContactList, ContactState, Contacts, SavedContact};
use crate::controller::StoreType;
use crate::error::identity_error::IdentityError;
use crate::service::identity_service::{Identity, IdentityService, KeyStatus};

/// Most identities looked up at once, when every contact is refreshed.
const REFRESH_CONCURRENCY: usize = 8;

/// A contact to add. Unknown fields are refused, rather than ignored.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewContact {
    /// Address of any document of the identity.
    pub address: String,
    /// Only optional for one that is blocked.
    pub nickname: Option<String>,
    pub state: ContactState,
    pub notes: Option<String>,
}

/// A change to a contact. What isn't given stays as it is.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContactUpdate {
    /// Address of the first document of the identity.
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ContactState>,
    /// Empty to remove them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// The result of refreshing every contact.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Refreshed {
    #[serde(flatten)]
    pub list: ContactList,
    /// The contacts that keep the details they had, as they couldn't be looked up.
    pub failed: Vec<FailedRefresh>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailedRefresh {
    pub identity: String,
    pub error: String,
}

/// Lets the user manage their contacts. This is for the user's own programs: the admin API, or an app
/// that embeds AntTP (see [`crate::run_embedded_server`]). Apps on the network must never reach it.
#[derive(Clone)]
pub struct ContactService {
    contacts: Arc<Contacts>,
    identity_service: IdentityService,
}

impl ContactService {
    pub fn new(contacts: Arc<Contacts>, identity_service: IdentityService) -> Self {
        Self { contacts, identity_service }
    }

    /// Every contact, with the details that were last found. Nothing is looked up.
    pub fn list(&self) -> ContactList {
        self.contacts.list()
    }

    pub fn get(&self, identity: &str) -> Result<Contact, ContactError> {
        self.contacts.get(identity)
    }

    /// Told of the revision of the list each time it changes.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.contacts.changes()
    }

    /// The list, once its revision isn't `revision`, or after `timeout` if nothing changes.
    pub async fn wait_for_change(&self, revision: u64, timeout: Duration) -> ContactList {
        let mut changes = self.contacts.changes();
        let _ = tokio::time::timeout(timeout, changes.wait_for(|current| *current != revision)).await;
        self.contacts.list()
    }

    /// Adds the identity that a document belongs to. It has to be looked up, to find its first document
    /// and check that the document really belongs to it.
    pub async fn add(&self, new: NewContact) -> Result<Contact, ContactError> {
        check(new.nickname.as_deref(), new.state, new.notes.as_deref())?;
        let address = canonical_address(&new.address)?;
        if self.contacts.get(&address).is_ok() {
            return Err(ContactError::Exists(address));
        }
        let (identity, details) = self.look_up(address).await?;
        let created = now();
        let contact = self.contacts.add(&identity, SavedContact {
            nickname: new.nickname, state: new.state, notes: new.notes.filter(|notes| !notes.is_empty()), created, updated: created, details,
        })?;
        info!("Added contact [{}] as {:?}", contact.identity, contact.state);
        Ok(contact)
    }

    pub fn update(&self, update: ContactUpdate) -> Result<Contact, ContactError> {
        let contact = self.contacts.update(&canonical_address(&update.identity)?, |contact| {
            if update.nickname.is_some() {
                contact.nickname = update.nickname;
            }
            if let Some(state) = update.state {
                contact.state = state;
            }
            if let Some(notes) = update.notes {
                contact.notes = Some(notes).filter(|notes| !notes.is_empty());
            }
        })?;
        info!("Contact [{}] is {:?}", contact.identity, contact.state);
        Ok(contact)
    }

    /// Removes a contact, so that its identity is unknown again. Gives the contact as it was.
    pub fn remove(&self, identity: &str) -> Result<Contact, ContactError> {
        let contact = self.contacts.remove(identity)?;
        info!("Removed contact [{}]", contact.identity);
        Ok(contact)
    }

    /// Looks up the details of a contact again. It keeps those it had if that fails, or finds less.
    pub async fn refresh(&self, identity: &str) -> Result<Contact, ContactError> {
        let identity = self.contacts.get(identity)?.identity;
        let head = valid(self.identity_service.resolve_head(identity.clone(), StoreType::Network).await?)?;
        if head.key_status == KeyStatus::Unresolved {
            return Err(IdentityError::Unresolved(format!("cannot find the latest document of [{}]. Try again later", identity)).into());
        }
        self.contacts.set_details(&identity, &head.chain.clone(), ContactDetails::of_head(head))
    }

    /// As [`Self::refresh`], for every contact. Each is saved once it is found, so that those are kept if
    /// the client doesn't wait for the slowest.
    pub async fn refresh_all(&self) -> Result<Refreshed, ContactError> {
        let identities = self.contacts.list().contacts.into_iter().map(|contact| contact.identity);
        let mut results = futures_util::stream::iter(identities)
            .map(|identity| async move { (self.refresh(&identity).await, identity) })
            .buffer_unordered(REFRESH_CONCURRENCY);
        let mut failed = vec![];
        while let Some((result, identity)) = results.next().await {
            match result {
                // removed meanwhile
                Ok(_) | Err(ContactError::NotFound(_)) => {}
                Err(e @ ContactError::Store(_)) => return Err(e),
                Err(e) => {
                    warn!("Cannot refresh contact [{}]: {}", identity, e);
                    failed.push(FailedRefresh { identity, error: e.to_string() });
                }
            }
        }
        Ok(Refreshed { list: self.contacts.list(), failed })
    }

    /// The identity that the document at `address` belongs to, and its details. The head may be
    /// unresolved, but not whether the document belongs to the identity: anyone can sign a document
    /// that claims to follow another one.
    async fn look_up(&self, address: String) -> Result<(String, ContactDetails), ContactError> {
        let found = valid(self.identity_service.resolve_identity(address.clone(), StoreType::Network).await?)?;
        let Some(identity) = found.identity.clone().filter(|_| found.chain.contains(&found.document)) else {
            return Err(IdentityError::Unresolved(format!("cannot find out which identity [{}] belongs to. Try again later", address)).into());
        };
        let head = if found.head.as_ref() == Some(&found.document) {
            found
        } else {
            valid(self.identity_service.resolve_head(identity.clone(), StoreType::Network).await?)?
        };
        Ok((identity, ContactDetails::of_head(head)))
    }
}

/// Refuses an identity whose chain is broken.
fn valid(identity: Identity) -> Result<Identity, IdentityError> {
    match identity.invalid_reason {
        Some(reason) => Err(IdentityError::InvalidChain(reason)),
        None => Ok(identity),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::contact::ContactFile;
    use crate::service::identity_service::tests::{with_seed, Store};
    use crate::service::identity_service::{Claims, IdentityRequest};

    const SEEDS: [&str; 4] = ["the first seed of the contact tests", "the second seed of the contact tests", "the third seed of the contact tests", "the last seed of the contact tests"];

    /// Contacts that look identities up in `store`.
    fn service(store: &Store, directory: &tempfile::TempDir) -> ContactService {
        let contacts = Contacts::open(ContactFile::new(directory.path().join("contacts.json"))).unwrap();
        ContactService::new(Arc::new(contacts), store.service(SEEDS[0]))
    }

    async fn create(store: &Store) -> String {
        let claims = Claims::from([("nickname".to_string(), "claimed".to_string())]);
        store.service(SEEDS[0]).create_identity(IdentityRequest { claims, ..with_seed(SEEDS[1]) }, StoreType::Network).await.unwrap().document
    }

    /// Rotates to the key of `SEEDS[key]`.
    async fn rotate(store: &Store, address: &str, key: usize, compromised: Vec<String>) -> String {
        let request = IdentityRequest { compromised, ..with_seed(SEEDS[key + 1]) };
        store.service(SEEDS[key]).rotate_identity(address.to_string(), request, StoreType::Network).await.unwrap().document
    }

    fn new(address: &str) -> NewContact {
        NewContact { address: address.to_string(), nickname: Some("alice".to_string()), state: ContactState::Known, notes: Some("met".to_string()) }
    }

    fn status(error: ContactError) -> u16 {
        actix_web::ResponseError::status_code(&error).as_u16()
    }

    #[tokio::test]
    async fn test_any_document_adds_its_identity_once() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let d0 = create(&store).await;
        let d1 = rotate(&store, &d0, 1, vec![]).await;
        for address in [&d1, &d0] {
            let service = service(&store, &directory);
            let added = service.add(new(address)).await.unwrap();
            assert_eq!((&added.identity, &added.details.head, added.details.key_status), (&d0, &d1, KeyStatus::Current));
            assert_eq!((added.nickname.as_deref(), added.notes.as_deref(), added.state), (Some("alice"), Some("met"), ContactState::Known));
            for again in [&d0, &d1] {
                let other = NewContact { nickname: Some("mallory".to_string()), ..new(again) };
                assert!(matches!(service.add(other).await, Err(ContactError::Exists(identity)) if identity == d0));
            }
            assert_eq!(service.list().contacts, [added]);
            service.remove(&d0).unwrap();
        }
    }

    #[tokio::test]
    async fn test_what_is_not_an_identity_is_refused() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        for (address, expected) in [("alice", 400), (&"ab".repeat(32) as &str, 404)] {
            assert_eq!(status(service.add(new(address)).await.unwrap_err()), expected, "{}", address);
        }
        assert_eq!(status(service.add(NewContact { nickname: None, ..new(&d0) }).await.unwrap_err()), 400);
        assert!(service.list().contacts.is_empty());
    }

    #[tokio::test]
    async fn test_unknown_identity_is_blocked_then_known() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        let blocked = service.add(NewContact { nickname: None, state: ContactState::Blocked, ..new(&d0) }).await.unwrap();
        assert_eq!((blocked.state, blocked.nickname), (ContactState::Blocked, None));
        let update = ContactUpdate { identity: d0.clone(), state: Some(ContactState::Known), ..Default::default() };
        assert_eq!(status(service.update(update.clone()).unwrap_err()), 400, "it needs a nickname");
        let known = service.update(ContactUpdate { nickname: Some("alice".to_string()), ..update }).unwrap();
        assert_eq!((known.state, known.nickname.as_deref(), known.notes.as_deref()), (ContactState::Known, Some("alice"), Some("met")));
        assert_eq!(service.update(ContactUpdate { identity: d0, notes: Some(String::new()), ..Default::default() }).unwrap().notes, None);
    }

    #[tokio::test]
    async fn test_refresh_follows_a_rotation_and_keeps_what_the_user_set() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        let added = service.add(new(&d0)).await.unwrap();
        assert_eq!(added.details.claims["nickname"], "claimed");

        let d1 = rotate(&store, &d0, 1, vec![]).await;
        assert_eq!(service.get(&d0).unwrap(), added, "nothing is looked up to read it");
        let refreshed = service.refresh(&d0).await.unwrap();
        assert_eq!(refreshed.details.head, d1);
        assert_ne!(refreshed.details.public_key, added.details.public_key);
        assert_eq!(Contact { details: added.details.clone(), ..refreshed }, added);

        let d2 = rotate(&store, &d1, 2, vec![d0.clone()]).await;
        let refreshed = service.refresh_all().await.unwrap();
        assert_eq!((&refreshed.list.contacts[0].details.head, refreshed.failed.len()), (&d2, 0));
        assert_eq!(status(service.refresh(&d1).await.unwrap_err()), 404);
    }

    #[tokio::test]
    async fn test_details_are_kept_while_the_network_cannot_be_reached() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        let d1 = rotate(&store, &d0, 1, vec![]).await;
        let added = service.add(new(&d0)).await.unwrap();

        *store.failing.lock().unwrap() = true;
        assert_eq!(status(service.refresh(&d0).await.unwrap_err()), 503);
        let refreshed = service.refresh_all().await.unwrap();
        assert_eq!((refreshed.failed[0].identity.as_str(), &refreshed.list.contacts), (d0.as_str(), &vec![added]));

        // a later document can't be checked, but the first one is the identity itself
        service.remove(&d0).unwrap();
        assert_eq!(status(service.add(new(&d1)).await.unwrap_err()), 503);
        let added = service.add(new(&d0)).await.unwrap();
        assert_eq!((&added.details.head, added.details.key_status), (&d0, KeyStatus::Unresolved));
        *store.failing.lock().unwrap() = false;
        assert_eq!(service.refresh(&d0).await.unwrap().details.head, d1);
    }

    #[tokio::test]
    async fn test_refresh_keeps_a_newer_document_that_the_network_no_longer_finds() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        let d1 = rotate(&store, &d0, 1, vec![]).await;
        let added = service.add(new(&d0)).await.unwrap();
        assert_eq!(added.details.head, d1);
        store.pointers.lock().unwrap().clear();
        assert_eq!(status(service.refresh(&d0).await.unwrap_err()), 503);
        assert_eq!(service.refresh_all().await.unwrap().failed.len(), 1);
        assert_eq!(service.get(&d0).unwrap(), added);
    }

    #[tokio::test]
    async fn test_each_contact_is_saved_as_it_is_refreshed() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let alice = create(&store).await;
        let (bob_seed, bob_next) = ("the first seed of bob in the contact tests", "the second seed of bob in the contact tests");
        let bob = store.service(bob_seed).create_identity(with_seed(bob_next), StoreType::Network).await.unwrap().document;
        for address in [&alice, &bob] {
            service.add(new(address)).await.unwrap();
        }
        rotate(&store, &alice, 1, vec![]).await;
        store.service(bob_next).rotate_identity(bob, with_seed("the last seed of bob in the contact tests"), StoreType::Network).await.unwrap();
        let before = service.list().revision;
        let refreshed = service.refresh_all().await.unwrap();
        // the revision changes with each save
        assert_eq!((refreshed.failed.len(), refreshed.list.revision), (0, before + 2));
    }

    #[tokio::test]
    async fn test_waiting_ends_with_a_change_or_the_time_limit() {
        let (store, directory) = (Store::default(), tempfile::tempdir().unwrap());
        let service = service(&store, &directory);
        let d0 = create(&store).await;
        let revision = service.list().revision;
        assert_eq!(service.wait_for_change(revision, Duration::from_millis(20)).await.revision, revision);
        let waiting = tokio::spawn({
            let service = service.clone();
            async move { service.wait_for_change(revision, Duration::from_secs(60)).await }
        });
        tokio::task::yield_now().await;
        service.add(new(&d0)).await.unwrap();
        let changed = waiting.await.unwrap();
        assert_eq!((changed.contacts.len(), &changed), (1, &service.list()));
        // a change that was missed
        assert_eq!(service.wait_for_change(revision, Duration::from_secs(60)).await, changed);
    }
}

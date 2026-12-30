use std::io;
use std::sync::Mutex;
use actix_web::http::StatusCode;
use actix_web::HttpResponse;
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use crate::admin::contact::contact_store::VERSION;
use crate::admin::contact::{is_deceptive, ContactStore, SavedContact, SavedContacts};
use crate::error::identity_error::IdentityError;
use crate::model::identity::{parse_address, Claims};
use crate::service::identity_service::{Identity, KeyStatus};

/// Most characters in a nickname.
const MAX_NICKNAME_LENGTH: usize = 256;
/// Most characters in the notes of a contact.
const MAX_NOTES_LENGTH: usize = 16 * 1024;

/// What the user decided about an identity. One that isn't in the list is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ContactState {
    Known,
    Blocked,
}

/// What was last found out about an identity on the network.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContactDetails {
    /// ML-DSA-65 public key of the head document, as hex.
    pub public_key: String,
    /// Address of the newest document of the identity.
    pub head: String,
    /// Status of the key of the head document. It is `unresolved` if there may be a newer one.
    pub key_status: KeyStatus,
    /// What the identity says about itself, by key. Anyone can claim anything, so it is untrusted text.
    pub claims: Claims,
    /// When this was found out.
    pub resolved: DateTime<Utc>,
}

impl ContactDetails {
    /// The details of an identity whose head is the document that was asked for.
    pub(super) fn of_head(identity: Identity) -> Self {
        Self { public_key: identity.public_key, head: identity.document, key_status: identity.key_status, claims: identity.claims, resolved: now() }
    }
}

/// An identity in the list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    /// Address of the first document of the identity.
    pub identity: String,
    /// The user's own name for it. Only one that is blocked can be without.
    pub nickname: Option<String>,
    pub state: ContactState,
    pub notes: Option<String>,
    pub created: DateTime<Utc>,
    /// When the user last changed it.
    pub updated: DateTime<Utc>,
    #[serde(flatten)]
    pub details: ContactDetails,
}

impl Contact {
    fn new(identity: &str, saved: &SavedContact) -> Self {
        let SavedContact { nickname, state, notes, created, updated, details } = saved.clone();
        Self { identity: identity.to_string(), nickname, state, notes, created, updated, details }
    }
}

/// Every contact, and a number that changes whenever any of them does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContactList {
    pub revision: u64,
    pub contacts: Vec<Contact>,
}

#[derive(Debug, thiserror::Error)]
pub enum ContactError {
    #[error("{0}")]
    Invalid(String),
    #[error("[{0}] is not a contact. Contacts are found by the address of the first document of their identity")]
    NotFound(String),
    #[error("[{0}] is already a contact")]
    Exists(String),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("cannot use the contacts in {0}")]
    Store(#[from] io::Error),
}

impl actix_web::ResponseError for ContactError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Exists(_) => StatusCode::CONFLICT,
            Self::Identity(e) => e.status_code(),
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut body = serde_json::json!({ "error": self.to_string() });
        if let Self::Exists(identity) = self {
            // it may have been added by the address of a later document
            body["identity"] = serde_json::json!(identity);
        }
        HttpResponse::build(self.status_code()).json(body)
    }
}

/// The time now, to the millisecond.
pub(super) fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(3)
}

/// The address of an identity in the form that contacts are kept by.
pub(super) fn canonical_address(address: &str) -> Result<String, ContactError> {
    parse_address(address).map(hex::encode).map_err(ContactError::Invalid)
}

/// The list. It is read when AntTP starts, and saved each time it changes.
pub struct Contacts {
    store: Box<dyn ContactStore>,
    saved: Mutex<SavedContacts>,
    revision: watch::Sender<u64>,
}

impl Contacts {
    /// Reads the contacts. Fails if they can't be read, rather than forget who is blocked.
    pub fn open(store: impl ContactStore + 'static) -> Result<Self, ContactError> {
        let saved = store.load()?;
        check_saved(&saved).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("the saved list: {}", e)))?;
        // from the time, so that a number from before a restart isn't seen as unchanged. As JavaScript
        // numbers can hold it, it isn't a string
        let revision = watch::Sender::new(Utc::now().timestamp_millis().max(0) as u64);
        Ok(Self { store: Box::new(store), saved: Mutex::new(saved), revision })
    }

    pub fn list(&self) -> ContactList {
        let saved = self.saved.lock().unwrap();
        ContactList { revision: *self.revision.borrow(), contacts: saved.contacts.iter().map(|(identity, contact)| Contact::new(identity, contact)).collect() }
    }

    /// Told of the revision each time a contact changes.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    pub fn get(&self, identity: &str) -> Result<Contact, ContactError> {
        let identity = canonical_address(identity)?;
        match self.saved.lock().unwrap().contacts.get(&identity) {
            Some(contact) => Ok(Contact::new(&identity, contact)),
            None => Err(ContactError::NotFound(identity)),
        }
    }

    /// Whether an identity is known or blocked, or neither. `identity` is as AntTP gives it.
    pub fn state(&self, identity: &str) -> Option<ContactState> {
        self.saved.lock().unwrap().contacts.get(identity).map(|contact| contact.state)
    }

    pub fn has_blocked(&self) -> bool {
        self.saved.lock().unwrap().contacts.values().any(|contact| contact.state == ContactState::Blocked)
    }

    pub(super) fn add(&self, identity: &str, contact: SavedContact) -> Result<Contact, ContactError> {
        check(contact.nickname.as_deref(), contact.state, contact.notes.as_deref())?;
        self.change(|saved| {
            if saved.contacts.contains_key(identity) {
                return Err(ContactError::Exists(identity.to_string()));
            }
            saved.removed.remove(identity);
            saved.contacts.insert(identity.to_string(), contact.clone());
            Ok(Contact::new(identity, &contact))
        })
    }

    /// Changes what the user decided about a contact.
    pub(super) fn update(&self, identity: &str, update: impl FnOnce(&mut SavedContact)) -> Result<Contact, ContactError> {
        self.change(|saved| {
            let contact = saved.contacts.get_mut(identity).ok_or_else(|| ContactError::NotFound(identity.to_string()))?;
            let before = contact.clone();
            update(contact);
            check(contact.nickname.as_deref(), contact.state, contact.notes.as_deref())?;
            if *contact != before {
                contact.updated = now();
            }
            Ok(Contact::new(identity, contact))
        })
    }

    pub fn remove(&self, identity: &str) -> Result<Contact, ContactError> {
        let identity = canonical_address(identity)?;
        self.change(|saved| {
            let contact = saved.contacts.remove(&identity).ok_or_else(|| ContactError::NotFound(identity.clone()))?;
            saved.removed.insert(identity.clone(), now());
            Ok(Contact::new(&identity, &contact))
        })
    }

    /// Replaces the details of a contact, and nothing else. `chain` has the documents that were followed
    /// to find them. An identity never gets shorter, so if the head that is saved isn't one of them, a
    /// newer document was missed, and its details are kept.
    pub(super) fn set_details(&self, identity: &str, chain: &[String], details: ContactDetails) -> Result<Contact, ContactError> {
        self.change(|saved| {
            let contact = saved.contacts.get_mut(identity).ok_or_else(|| ContactError::NotFound(identity.to_string()))?;
            if !chain.contains(&contact.details.head) {
                return Err(IdentityError::Unresolved(format!(
                    "the latest document of [{}] that is known, [{}], was not found this time. Try again later", identity, contact.details.head)).into());
            }
            // another refresh may have finished first
            if details.resolved >= contact.details.resolved {
                contact.details = details;
            }
            Ok(Contact::new(identity, contact))
        })
    }

    /// Makes a change, and saves it. If it is refused or can't be saved, it isn't made.
    fn change<T>(&self, change: impl FnOnce(&mut SavedContacts) -> Result<T, ContactError>) -> Result<T, ContactError> {
        let mut saved = self.saved.lock().unwrap();
        let mut changed = saved.clone();
        let result = change(&mut changed)?;
        if changed != *saved {
            self.store.save(&changed)?;
            *saved = changed;
            // while the list is locked, so that it is never listed with the wrong revision
            self.revision.send_modify(|revision| *revision += 1);
        }
        Ok(result)
    }
}

/// Checks what the user can set.
pub(super) fn check(nickname: Option<&str>, state: ContactState, notes: Option<&str>) -> Result<(), ContactError> {
    let invalid = |reason: String| Err(ContactError::Invalid(reason));
    match nickname {
        None if state == ContactState::Known => return invalid("a contact that is known needs a nickname".to_string()),
        Some(nickname) if nickname.trim().is_empty() => return invalid("the nickname is empty".to_string()),
        Some(nickname) if nickname.chars().count() > MAX_NICKNAME_LENGTH => return invalid(format!("the nickname is longer than {} characters", MAX_NICKNAME_LENGTH)),
        Some(nickname) if nickname.chars().any(is_deceptive) => return invalid("the nickname has characters that can't be seen, or that change how it is shown".to_string()),
        _ => {}
    }
    if notes.is_some_and(|notes| notes.chars().count() > MAX_NOTES_LENGTH) {
        return invalid(format!("the notes are longer than {} characters", MAX_NOTES_LENGTH));
    }
    Ok(())
}

fn check_saved(saved: &SavedContacts) -> Result<(), String> {
    if saved.version != VERSION {
        return Err(format!("it has version [{}], not [{}]", saved.version, VERSION));
    }
    for identity in saved.contacts.keys().chain(saved.removed.keys()) {
        // another form of an address would never match an identity
        if !canonical_address(identity).is_ok_and(|address| address == *identity) {
            return Err(format!("[{}] is not the address of an identity", identity));
        }
    }
    saved.contacts.iter().try_for_each(|(identity, contact)| check(contact.nickname.as_deref(), contact.state, contact.notes.as_deref()).map_err(|e| format!("[{}]: {}", identity, e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::admin::contact::ContactFile;

    fn address(byte: u8) -> String {
        hex::encode([byte; 32])
    }

    fn contact(nickname: Option<&str>, state: ContactState) -> SavedContact {
        let details = ContactDetails { public_key: "ab".to_string(), head: address(9), key_status: KeyStatus::Current, claims: Claims::new(), resolved: now() };
        SavedContact { nickname: nickname.map(str::to_string), state, notes: None, created: now(), updated: now(), details }
    }

    fn file(directory: &tempfile::TempDir) -> std::path::PathBuf {
        directory.path().join("anttp/contacts.json")
    }

    fn open(directory: &tempfile::TempDir) -> Contacts {
        Contacts::open(ContactFile::new(file(directory))).unwrap()
    }

    #[test]
    fn test_contacts_are_kept_and_can_be_changed() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        assert!(contacts.list().contacts.is_empty());
        let alice = contacts.add(&address(1), contact(Some("alice"), ContactState::Known)).unwrap();
        contacts.add(&address(2), contact(None, ContactState::Blocked)).unwrap();
        assert!(matches!(contacts.add(&address(1), contact(Some("other"), ContactState::Known)), Err(ContactError::Exists(_))));

        for contacts in [contacts, open(&directory)] {
            assert_eq!(contacts.get(&address(1).to_uppercase()).unwrap(), alice);
            assert_eq!([1, 2, 3].map(|byte| contacts.state(&address(byte))), [Some(ContactState::Known), Some(ContactState::Blocked), None]);
        }

        let contacts = open(&directory);
        assert!(matches!(contacts.update(&address(2), |contact| contact.state = ContactState::Known), Err(ContactError::Invalid(_))), "it has no nickname");
        assert_eq!(contacts.state(&address(2)), Some(ContactState::Blocked));
        contacts.update(&address(1), |contact| contact.state = ContactState::Blocked).unwrap();
        contacts.remove(&address(2)).unwrap();
        assert!(matches!(contacts.remove(&address(2)), Err(ContactError::NotFound(_))));
        for contacts in [contacts, open(&directory)] {
            assert_eq!([1, 2].map(|byte| contacts.state(&address(byte))), [Some(ContactState::Blocked), None]);
        }
    }

    #[test]
    fn test_removed_contacts_are_marked_until_added_again() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        let removed = || ContactFile::new(file(&directory)).load().unwrap().removed.into_keys().collect::<Vec<_>>();
        contacts.add(&address(1), contact(Some("alice"), ContactState::Known)).unwrap();
        contacts.remove(&address(1)).unwrap();
        assert_eq!(removed(), [address(1)]);
        assert!(matches!(contacts.set_details(&address(1), &[address(9)], contact(None, ContactState::Known).details), Err(ContactError::NotFound(_))));
        assert!(contacts.list().contacts.is_empty(), "a refresh doesn't bring it back");
        contacts.add(&address(1), contact(Some("alice"), ContactState::Known)).unwrap();
        assert!(removed().is_empty());
    }

    #[test]
    fn test_only_the_users_changes_count_as_updates() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        let old = DateTime::from_timestamp(1, 0).unwrap();
        contacts.add(&address(1), SavedContact { created: old, updated: old, ..contact(Some("alice"), ContactState::Known) }).unwrap();
        let (mut changes, added) = (contacts.changes(), contacts.list().revision);

        contacts.update(&address(1), |_| {}).unwrap();
        assert_eq!(contacts.list().revision, added, "nothing changed");
        contacts.set_details(&address(1), &[address(9), address(3)], ContactDetails { head: address(3), ..contact(None, ContactState::Known).details }).unwrap();
        let refreshed = contacts.get(&address(1)).unwrap();
        assert_eq!((refreshed.details.head, refreshed.updated), (address(3), old));
        assert!(changes.has_changed().unwrap());
        assert_eq!((contacts.list().revision, *changes.borrow_and_update()), (added + 1, added + 1));

        let updated = contacts.update(&address(1), |contact| contact.notes = Some("met".to_string())).unwrap();
        assert!(updated.updated > old && updated.created == old);
    }

    #[test]
    fn test_details_never_go_back_to_older_ones() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        contacts.add(&address(1), contact(Some("alice"), ContactState::Known)).unwrap();
        let details = |head, seconds| ContactDetails { head: address(head), resolved: now() + chrono::Duration::seconds(seconds), ..contact(None, ContactState::Known).details };
        let newer = contacts.set_details(&address(1), &[address(9), address(3)], details(3, 60)).unwrap();
        assert_eq!(newer.details.head, address(3));
        // a slow refresh that began before the head was replaced, whenever it ends
        for seconds in [30, 90] {
            assert!(matches!(contacts.set_details(&address(1), &[address(9)], details(9, seconds)), Err(ContactError::Identity(IdentityError::Unresolved(_)))));
        }
        assert_eq!(contacts.set_details(&address(1), &[address(9), address(3)], details(3, 30)).unwrap(), newer);
        assert_eq!(contacts.get(&address(1)).unwrap(), newer);
    }

    #[test]
    fn test_invalid_nicknames_and_notes_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        for nickname in ["", "  ", "a\nb", "a\u{1b}[2Jb", "a\u{202e}b", "a\u{200b}b", &"a".repeat(257)] {
            assert!(matches!(contacts.add(&address(1), contact(Some(nickname), ContactState::Known)), Err(ContactError::Invalid(_))), "{:?}", nickname);
        }
        let notes = SavedContact { notes: Some("a".repeat(MAX_NOTES_LENGTH + 1)), ..contact(Some("a"), ContactState::Known) };
        assert!(matches!(contacts.add(&address(1), notes), Err(ContactError::Invalid(_))));
        assert!(matches!(contacts.get("alice"), Err(ContactError::Invalid(_))));
        assert!(!file(&directory).exists());
    }

    #[test]
    fn test_change_that_cannot_be_saved_is_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let contacts = open(&directory);
        let revision = contacts.list().revision;
        // a file where the directory should be
        fs::write(directory.path().join("anttp"), "").unwrap();
        assert!(matches!(contacts.add(&address(1), contact(Some("alice"), ContactState::Known)), Err(ContactError::Store(_))));
        assert_eq!(contacts.list(), ContactList { revision, contacts: vec![] });
    }

    #[test]
    fn test_unreadable_file_is_refused_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        open(&directory).add(&address(0xab), contact(Some("alice"), ContactState::Known)).unwrap();
        let valid = fs::read_to_string(file(&directory)).unwrap();
        for content in [
            "".to_string(), "{".to_string(),
            valid.replace("\"version\": 1", "\"version\": 2"),
            valid.replace(&address(0xab), &address(0xab).to_uppercase()),
            valid.replace(&address(0xab), "alice"),
            valid.replace("\"known\"", "\"friend\""),
            valid.replace("\"nickname\"", "\"name\""),
            valid.replace("\"alice\"", "\"\""),
        ] {
            assert_ne!(content, valid);
            fs::write(file(&directory), &content).unwrap();
            assert!(matches!(Contacts::open(ContactFile::new(file(&directory))), Err(ContactError::Store(_))), "{}", content);
            assert_eq!(fs::read_to_string(file(&directory)).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_file_can_only_be_read_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        open(&directory).add(&address(1), contact(Some("alice"), ContactState::Known)).unwrap();
        assert_eq!(fs::metadata(file(&directory)).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

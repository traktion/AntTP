use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use crate::admin::contact::{ContactDetails, ContactState};
use crate::admin::private_file::write_private_file;

pub(super) const VERSION: u32 = 1;

/// Where the contacts are kept, so that it can be replaced.
pub trait ContactStore: Send + Sync {
    /// The saved contacts, or none if nothing was saved yet.
    fn load(&self) -> io::Result<SavedContacts>;

    /// Replaces what is saved. A crash must leave either the old contacts or the new ones.
    fn save(&self, contacts: &SavedContacts) -> io::Result<()>;
}

/// A contact as it is saved, under the address of its identity. Unknown fields are refused, as they
/// would be lost when it is next saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedContact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    pub state: ContactState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub created: DateTime<Utc>,
    /// When the user last changed it. Refreshing its details doesn't, so that a refresh on one device
    /// never replaces a change made on another when their lists are merged.
    pub updated: DateTime<Utc>,
    pub details: ContactDetails,
}

/// Everything that is saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedContacts {
    pub version: u32,
    pub contacts: BTreeMap<String, SavedContact>,
    /// When each contact that is no longer in the list was removed, so that merging the list of another
    /// device doesn't bring it back.
    #[serde(default)]
    pub removed: BTreeMap<String, DateTime<Utc>>,
}

impl Default for SavedContacts {
    fn default() -> Self {
        Self { version: VERSION, contacts: BTreeMap::new(), removed: BTreeMap::new() }
    }
}

/// Keeps contacts in a JSON file that only the user's account can read.
#[derive(Clone, Debug)]
pub struct ContactFile {
    path: PathBuf,
}

impl ContactFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn context(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("[{}]: {}", self.path.display(), e))
    }
}

impl ContactStore for ContactFile {
    fn load(&self) -> io::Result<SavedContacts> {
        match fs::read(&self.path) {
            Ok(content) => serde_json::from_slice(&content).map_err(|e| self.context(e.into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SavedContacts::default()),
            Err(e) => Err(self.context(e)),
        }
    }

    fn save(&self, contacts: &SavedContacts) -> io::Result<()> {
        serde_json::to_vec_pretty(contacts).map_err(io::Error::from)
            .and_then(|content| write_private_file(&self.path, &content))
            .map_err(|e| self.context(e))
    }
}

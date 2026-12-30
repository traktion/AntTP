//! The user's private list of the identities they know, or have blocked.
//!
//! A valid signature shows which identity signed some data, not who they are. A contact is an identity
//! that the user has checked once, so that later signatures can be compared with it. It is kept by the
//! address of the identity's first document, which stays the same when its key is rotated.
//!
//! [`Contacts`] keeps the list, in a [`ContactStore`], and [`ContactService`] looks identities up and
//! changes it. It gives no permissions, and the public APIs must never return it.

mod contact_service;
mod contact_store;
mod contacts;

pub use contact_service::{ContactService, ContactUpdate, FailedRefresh, NewContact, Refreshed};
pub use contact_store::{ContactFile, ContactStore, SavedContact, SavedContacts};
pub use contacts::{Contact, ContactDetails, ContactError, ContactList, ContactState, Contacts};

/// Whether a character can change how the text around it is shown: control characters (e.g. those of a
/// terminal), and those that are invisible or change the direction of text.
pub(crate) fn is_deceptive(c: char) -> bool {
    c.is_control() || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

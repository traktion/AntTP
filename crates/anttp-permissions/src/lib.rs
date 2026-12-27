//! Which apps may write through AntTP.
//!
//! An app is known by the origin that browsers send with its requests. It is undecided until the
//! user allows or blocks it. This crate knows nothing of HTTP servers or of what is written: it
//! only parses origins, keeps the decisions, and answers whether an app is allowed.

mod origin;
mod permissions;

pub use origin::{App, Origin, OriginError};
pub use permissions::{PermissionError, Permissions, State};

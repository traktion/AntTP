//! Which apps may write through AntTP.
//!
//! An app is known by the origin that browsers send with its requests. It is undecided until the
//! user allows or blocks it. [`origin`] and [`permissions`] know nothing of HTTP servers or of what is
//! written: they only parse origins, keep the decisions, and answer whether an app is allowed.
//! [`middleware`] applies that to requests.

pub mod middleware;
mod origin;
mod permissions;

pub use origin::{App, Origin, OriginError};
pub use permissions::{PermissionError, Permissions, State};

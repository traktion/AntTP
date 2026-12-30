//! Which apps may write through AntTP.
//!
//! An app is known by the origin that browsers send with its requests. It is undecided until the
//! user allows or blocks it. [`Permissions`] keeps the decisions, and [`middleware`] applies them to
//! requests. An app allowed by name is undecided again once other content is served at that name,
//! which the resolver reports, so that checking a request never needs a lookup.
//!
//! [`PermissionService`] is how the user makes the decisions. The public REST API only uses
//! [`middleware`], and tells an app its own state.

mod app;
pub mod middleware;
mod permission_service;
mod permissions;

pub use app::{App, OriginError};
pub use permissions::{AppSettings, AppState, PermissionError, Permissions};
pub use permission_service::{AppUpdate, PermissionService};

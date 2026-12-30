//! The private admin API, which the user's browser and command line use to choose which apps
//! may write, and to keep the user's contacts.
//!
//! It has a port of its own, as the apps that AntTP serves can reach the REST API, and an app must not
//! be able to allow itself, or read the contacts. Other browsers and programs can still connect to that port, so every
//! request needs a token that only the user's account can read, see [`guard`].

pub mod client;
pub mod contact;
pub mod controller;
pub mod guard;
pub mod permission;
mod private_file;

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use actix_web::dev::Server;
use actix_web::web::Data;
use actix_web::error::InternalError;
use actix_web::{middleware, web, App, HttpResponse, HttpServer};
use log::info;
use serde_json::json;
use crate::admin::guard::AdminToken;
use crate::admin::contact::ContactService;
use crate::admin::controller::{contacts_controller, permission_controller};
use crate::admin::permission::PermissionService;
use crate::admin::private_file::write_private_file;
use crate::reserved_host;

/// What the user's own programs can do, through the admin API or as functions of an app that has AntTP
/// inside it.
#[derive(Clone)]
pub struct AdminServices {
    /// Only with `--app-permissions`.
    pub permission_service: Option<PermissionService>,
    pub contact_service: ContactService,
}

/// The address of the admin API. It is never on another one, whatever AntTP itself listens on.
pub fn address(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

/// A malformed request, as JSON like every other error.
fn invalid(error: String) -> actix_web::Error {
    let response = HttpResponse::BadRequest().json(json!({ "error": error }));
    InternalError::from_response(error, response).into()
}

/// Answers `/apps` when app permissions are off, so that a client can tell why it can't use them.
async fn no_app_permissions() -> HttpResponse {
    HttpResponse::NotFound().json(json!({ "error": "AntTP was started without --app-permissions, so there are no apps to manage" }))
}

/// The admin API, listening on `port`, with a new token in `token_file`.
pub fn start(port: u16, token_file: &str, services: AdminServices) -> io::Result<Server> {
    let context = |what: &str, e: io::Error| io::Error::new(e.kind(), format!("cannot {} for the admin API: {}", what, e));
    let token = Data::new(AdminToken::new());
    let permission_service = services.permission_service.map(Data::new);
    let contact_service = Data::new(services.contact_service);
    let server = HttpServer::new({
        let token = token.clone();
        move || {
            let app = App::new()
                .wrap(middleware::from_fn(guard::check))
                .wrap(middleware::Logger::default())
                .app_data(token.clone())
                .app_data(web::JsonConfig::default().error_handler(|e, _| invalid(e.to_string())))
                .app_data(web::QueryConfig::default().error_handler(|e, _| invalid(e.to_string())))
                .app_data(contact_service.clone())
                .route("/contacts", web::get().to(contacts_controller::get_contacts))
                .route("/contacts", web::post().to(contacts_controller::post_contact))
                .route("/contacts", web::put().to(contacts_controller::put_contact))
                .route("/contacts", web::delete().to(contacts_controller::delete_contact))
                .route("/contacts/refresh", web::post().to(contacts_controller::refresh_contacts))
                .default_service(web::to(reserved_host::not_found));
            let Some(permission_service) = &permission_service else { return app.route("/apps", web::to(no_app_permissions)) };
            app.app_data(permission_service.clone())
                .route("/apps", web::get().to(permission_controller::get_apps))
                .route("/apps", web::put().to(permission_controller::put_app))
                .route("/apps", web::delete().to(permission_controller::delete_app))
        }
    })
        .workers(1)
        // it stops along with AntTP
        .disable_signals()
        .bind(address(port)).map_err(|e| context(&format!("listen on [{}]", address(port)), e))?;
    // only once the port is ours, or this would replace the token of an AntTP that is already running
    write_private_file(Path::new(token_file), token.as_str().as_bytes()).map_err(|e| context(&format!("write the token to [{}]", token_file), e))?;
    info!("Starting admin listener on [{}], with its token in [{}]", address(port), token_file);
    Ok(server.run())
}

use actix_web::http::header;
use actix_web::web::Data;
use actix_web::{HttpRequest, HttpResponse};
use serde::Serialize;
use utoipa::ToSchema;
use crate::admin::permission::middleware::app_of;
use crate::admin::permission::{Permissions, AppState};

/// The caller's own permission.
#[derive(Serialize, ToSchema)]
pub struct AppPermission {
    /// The app, always as `anttp://<host>`, or `none` for a client that sends no `Origin`. It is `null`
    /// for an origin that can't be allowed.
    #[schema(example = "anttp://my-app")]
    origin: String,
    state: AppState,
}

#[utoipa::path(
    get,
    path = "/permissions",
    responses(
        (status = OK, description = "Whether the app that asks may write. It is told nothing about other apps", body = AppPermission),
        (status = NOT_FOUND, description = "AntTP was started without --app-permissions")
    ),
)]
pub async fn get_permissions(request: HttpRequest, permissions: Data<Permissions>) -> HttpResponse {
    let permission = match app_of(request.headers()) {
        Ok(app) => AppPermission { origin: app.origin(), state: permissions.state(&app) },
        // e.g. a sandboxed frame
        Err(_) => AppPermission { origin: "null".to_string(), state: AppState::Blocked },
    };
    HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store")).json(permission)
}

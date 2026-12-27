use actix_web::http::header;
use actix_web::web::Data;
use actix_web::{HttpRequest, HttpResponse};
use crate::permission::State;
use crate::permission::middleware::app_of;
use crate::service::permission_service::{AppPermission, PermissionService};

#[utoipa::path(
    get,
    path = "/permissions",
    responses(
        (status = OK, description = "Whether the app that asks may write. It is told nothing about other apps", body = AppPermission),
        (status = NOT_FOUND, description = "AntTP was started without --app-permissions")
    ),
)]
pub async fn get_permissions(request: HttpRequest, permission_service: Data<PermissionService>) -> HttpResponse {
    let (origin, state) = match app_of(request.headers()) {
        Ok(app) => (app.to_string(), permission_service.state(&app).await),
        // e.g. a sandboxed frame, which can't be allowed
        Err(_) => ("null".to_string(), State::Blocked),
    };
    HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(AppPermission { origin, state: state.into() })
}

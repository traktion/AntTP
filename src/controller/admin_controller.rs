use actix_web::web::{Data, Json, Query};
use actix_web::HttpResponse;
use serde::Deserialize;
use serde_json::json;
use crate::permission::PermissionError;
use crate::service::permission_service::{AppUpdate, PermissionService};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionalOrigin {
    origin: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredOrigin {
    origin: String,
}

/// One app, even if nothing was decided about it, or else every app that is allowed or blocked.
pub async fn get_apps(query: Query<OptionalOrigin>, permission_service: Data<PermissionService>) -> Result<HttpResponse, PermissionError> {
    Ok(match &query.origin {
        Some(origin) => HttpResponse::Ok().json(permission_service.app(origin)?),
        None => HttpResponse::Ok().json(json!({ "apps": permission_service.apps() })),
    })
}

pub async fn put_app(update: Json<AppUpdate>, permission_service: Data<PermissionService>) -> Result<HttpResponse, PermissionError> {
    Ok(HttpResponse::Ok().json(permission_service.update(&update).await?))
}

pub async fn delete_app(query: Query<RequiredOrigin>, permission_service: Data<PermissionService>) -> Result<HttpResponse, PermissionError> {
    Ok(HttpResponse::Ok().json(permission_service.remove(&query.origin)?))
}

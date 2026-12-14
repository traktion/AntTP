use actix_web::{Error, HttpResponse};
use actix_web::web::Data;
use log::debug;
use crate::service::command_service::{CommandCount, CommandList, CommandService};

#[utoipa::path(
    get,
    path = "/anttp-0/command",
    responses(
        (status = OK, response = CommandList),
    )
)]
pub async fn get_commands(command_service: Data<CommandService>) -> Result<HttpResponse, Error> {
    debug!("Getting command list");
    Ok(HttpResponse::Ok().json(command_service.get_commands().await?))
}

/// Sends the writes that are waiting for a batch of chunks to fill now, instead of when their
/// window (`--chunk-batch-window`) ends. Returns how many there were.
#[utoipa::path(
    post,
    path = "/anttp-0/command/flush",
    responses(
        (status = OK, response = CommandCount),
    )
)]
pub async fn flush_commands(command_service: Data<CommandService>) -> HttpResponse {
    debug!("Flushing command queue");
    HttpResponse::Ok().json(command_service.flush_commands())
}

/// Drops the writes that have not started, for good. Those that are paid for, or may be, are kept.
/// Returns how many were dropped.
#[utoipa::path(
    post,
    path = "/anttp-0/command/clear",
    responses(
        (status = OK, response = CommandCount),
    )
)]
pub async fn clear_commands(command_service: Data<CommandService>) -> HttpResponse {
    debug!("Clearing command queue");
    HttpResponse::Ok().json(command_service.clear_commands())
}

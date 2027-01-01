use actix_web::{HttpRequest, HttpResponse};
use actix_web::web::{Data, Path};
use log::debug;
use crate::client::command::query::CommandQuery;
use crate::error::command_query_error::CommandQueryError;
use crate::service::command_service::{Command, CommandList, CommandService, QueueList};

#[utoipa::path(
    get,
    path = "/commands",
    params(CommandQuery),
    responses(
        (status = OK, description = "A page of the commands that match", body = CommandList),
        (status = BAD_REQUEST, description = "A parameter is unknown or invalid"),
    )
)]
pub async fn get_commands(request: HttpRequest, command_service: Data<CommandService>) -> Result<HttpResponse, CommandQueryError> {
    // not `web::Query`, which does not accept repeated keys
    let query: CommandQuery = serde_html_form::from_str(request.query_string())
        .map_err(|e| CommandQueryError::BadRequest(e.to_string()))?;
    debug!("Getting command list: [{:?}]", query);
    Ok(HttpResponse::Ok().json(command_service.get_commands(&query)))
}

#[utoipa::path(
    get,
    path = "/commands/{id}",
    params(
        ("id" = String, Path, description = "Command ID"),
    ),
    responses(
        (status = OK, description = "The command", body = Command),
        (status = BAD_REQUEST, description = "Not a command ID"),
        (status = NOT_FOUND, description = "The command is not listed"),
    )
)]
pub async fn get_command(id: Path<String>, command_service: Data<CommandService>) -> Result<HttpResponse, CommandQueryError> {
    debug!("Getting command [{}]", id);
    Ok(HttpResponse::Ok().json(command_service.get_command(&id)?))
}

#[utoipa::path(
    get,
    path = "/queues",
    responses(
        (status = OK, description = "Every queue, with the commands on it", body = QueueList),
    )
)]
pub async fn get_queues(command_service: Data<CommandService>) -> HttpResponse {
    debug!("Getting queue list");
    HttpResponse::Ok().json(command_service.get_queues())
}

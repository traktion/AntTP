use std::time::Duration;
use actix_web::web::{Data, Json, Query};
use actix_web::HttpResponse;
use serde::Deserialize;
use crate::admin::contact::{ContactError, ContactService, ContactUpdate, NewContact};

/// Longest that a request waits for a change. It is less than the 30 seconds that many clients wait.
const WATCH_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContactsQuery {
    identity: Option<String>,
    after: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionalIdentity {
    identity: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredIdentity {
    identity: String,
}

/// One contact, or else every contact. With `after`, waits until the list isn't at that revision.
pub async fn get_contacts(query: Query<ContactsQuery>, contact_service: Data<ContactService>) -> Result<HttpResponse, ContactError> {
    Ok(match (&query.identity, query.after) {
        (Some(_), Some(_)) => return Err(ContactError::Invalid("only the whole list can be watched, so give either identity or after".to_string())),
        (Some(identity), None) => HttpResponse::Ok().json(contact_service.get(identity)?),
        (None, Some(revision)) => HttpResponse::Ok().json(contact_service.wait_for_change(revision, WATCH_TIMEOUT).await),
        (None, None) => HttpResponse::Ok().json(contact_service.list()),
    })
}

pub async fn post_contact(contact: Json<NewContact>, contact_service: Data<ContactService>) -> Result<HttpResponse, ContactError> {
    Ok(HttpResponse::Created().json(contact_service.add(contact.into_inner()).await?))
}

pub async fn put_contact(update: Json<ContactUpdate>, contact_service: Data<ContactService>) -> Result<HttpResponse, ContactError> {
    Ok(HttpResponse::Ok().json(contact_service.update(update.into_inner())?))
}

pub async fn delete_contact(query: Query<RequiredIdentity>, contact_service: Data<ContactService>) -> Result<HttpResponse, ContactError> {
    Ok(HttpResponse::Ok().json(contact_service.remove(&query.identity)?))
}

/// Looks up one contact again, or else every contact.
pub async fn refresh_contacts(query: Query<OptionalIdentity>, contact_service: Data<ContactService>) -> Result<HttpResponse, ContactError> {
    Ok(match &query.identity {
        Some(identity) => HttpResponse::Ok().json(contact_service.refresh(identity).await?),
        None => HttpResponse::Ok().json(contact_service.refresh_all().await?),
    })
}

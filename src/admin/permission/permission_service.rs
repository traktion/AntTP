use std::time::Duration;
use actix_web::http::header::HeaderMap;
use actix_web::web::Data;
use log::info;
use mockall_double::double;
use serde::{Deserialize, Serialize};
use crate::admin::permission::{App, AppSettings, AppState, PermissionError, Permissions};
use crate::reserved_host;
#[double]
use crate::service::resolver_service::ResolverService;

/// A change to an app. Unknown settings are refused, rather than ignored.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppUpdate {
    /// Its origin, starting with `anttp://` or `http://`, or `none` for clients that send none.
    pub origin: String,
    /// Allowed or blocked.
    pub write: AppState,
    /// Seconds until an allowed app is undecided again. It also is once AntTP restarts.
    pub expires_in: Option<u64>,
}

/// Lets the user choose which apps may write. This is for the user's own programs: the admin API, or
/// an app that embeds AntTP (see [`crate::run_embedded_server`]). Apps on the network must never reach it.
#[derive(Clone)]
pub struct PermissionService {
    permissions: Data<Permissions>,
    resolver_service: ResolverService,
}

impl PermissionService {
    pub fn new(permissions: Data<Permissions>, resolver_service: ResolverService) -> Self {
        Self { permissions, resolver_service }
    }

    /// Every app that is allowed or blocked.
    pub fn apps(&self) -> Vec<AppSettings> {
        self.permissions.apps()
    }

    pub fn app(&self, origin: &str) -> Result<AppSettings, PermissionError> {
        Ok(self.permissions.settings(&App::from_origin(origin)?))
    }

    /// Allows or blocks an app. If its origin is a name, it is allowed for what the name leads to now.
    pub async fn update(&self, update: &AppUpdate) -> Result<AppSettings, PermissionError> {
        let app = App::from_origin(&update.origin)?;
        match (update.write, update.expires_in) {
            (AppState::Undecided, _) => return Err(PermissionError::Invalid("an app can only be allowed or blocked. Remove it to be asked about it again")),
            (AppState::Blocked, Some(_)) => return Err(PermissionError::Invalid("only an app that is allowed can expire")),
            (AppState::Allowed, Some(0)) => return Err(PermissionError::Invalid("expires_in must be at least 1 second")),
            (AppState::Blocked, None) => self.permissions.block(app.clone())?,
            (AppState::Allowed, expires_in) => {
                let content = self.content(&app).await?;
                self.permissions.allow(app.clone(), content, expires_in.map(Duration::from_secs))?;
            }
        }
        info!("[{}] is now {:?}", app.origin(), update.write);
        Ok(self.permissions.settings(&app))
    }

    /// Forgets what was decided about an app, so that it is undecided again.
    pub fn remove(&self, origin: &str) -> Result<AppSettings, PermissionError> {
        let app = App::from_origin(origin)?;
        self.permissions.remove(&app)?;
        info!("[{}] is now undecided", app.origin());
        Ok(self.permissions.settings(&app))
    }

    /// The address that an app is served from. There is none for clients without an origin, for AntTP's
    /// own pages (e.g. the Swagger UI), or for apps opened by path, which can't be told apart.
    async fn content(&self, app: &App) -> Result<Option<String>, PermissionError> {
        let Some(host) = app.host() else { return Ok(None) };
        if app.is_shared() || reserved_host::classify(host).is_some() {
            return Ok(None);
        }
        // as it is served, so that this is the address that the permissions are told of
        match self.resolver_service.resolve(host, "", &HeaderMap::new()).await {
            Ok(Some(resolved)) => Ok(Some(hex::encode(resolved.xor_name))),
            Ok(None) => Err(PermissionError::NotFound(app.origin())),
            Err(e) => {
                info!("cannot look up [{}]: {}", app.origin(), e);
                Err(PermissionError::NotFound(app.origin()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GetError;
    use crate::service::resolver_service::ResolvedAddress;

    /// A service with no decisions, where `my-app` leads to an address and `broken` can't be read.
    fn service(directory: &tempfile::TempDir) -> PermissionService {
        let mut resolver_service = ResolverService::default();
        resolver_service.expect_resolve().returning(|host, _, _| match host {
            "my-app" => Ok(Some(ResolvedAddress::new(true, None, [0xab; 32], "".to_string(), true, true, true, 60))),
            "broken" => Err(GetError::ArchiveIndexUnreadable("test".to_string())),
            "other" => Ok(None),
            _ => panic!("[{}] was looked up", host),
        });
        PermissionService::new(Data::new(Permissions::open(directory.path().join("permissions.json")).unwrap()), resolver_service)
    }

    fn update(origin: &str, write: AppState, expires_in: Option<u64>) -> AppUpdate {
        AppUpdate { origin: origin.to_string(), write, expires_in }
    }

    #[tokio::test]
    async fn test_app_is_allowed_for_what_its_name_leads_to_then_blocked_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let service = service(&directory);
        let undecided = AppSettings { origin: "anttp://my-app".to_string(), write: AppState::Undecided, content: None, expires_in: None };
        assert_eq!(service.app("http://my-app").unwrap(), undecided);

        let allowed = AppSettings { write: AppState::Allowed, content: Some("ab".repeat(32)), ..undecided.clone() };
        assert_eq!(service.update(&update("http://my-app", AppState::Allowed, None)).await.unwrap(), allowed);
        assert_eq!((service.app("anttp://my-app").unwrap(), service.apps()), (allowed.clone(), vec![allowed]));

        let blocked = AppSettings { write: AppState::Blocked, ..undecided.clone() };
        assert_eq!(service.update(&update("anttp://my-app", AppState::Blocked, None)).await.unwrap(), blocked);
        assert_eq!(service.apps(), [blocked]);
        assert_eq!(service.remove("http://my-app").unwrap(), undecided);
        assert_eq!(service.apps(), []);
    }

    #[tokio::test]
    async fn test_app_is_allowed_for_a_limited_time() {
        let directory = tempfile::tempdir().unwrap();
        let service = service(&directory);
        for origin in ["anttp://my-app", "http://localhost:18888"] {
            let allowed = service.update(&update(origin, AppState::Allowed, Some(900))).await.unwrap();
            assert_eq!((allowed.write, allowed.expires_in), (AppState::Allowed, Some(900)));
        }
        service.update(&update("anttp://my-app", AppState::Allowed, Some(1))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(service.app("anttp://my-app").unwrap().write, AppState::Undecided);
        assert_eq!(service.apps().len(), 1, "only the other one is listed");
    }

    #[tokio::test]
    async fn test_apps_with_no_content_of_their_own_are_allowed() {
        let directory = tempfile::tempdir().unwrap();
        let service = service(&directory);
        for origin in ["none", "anttp://swagger.anttp"] {
            let allowed = service.update(&update(origin, AppState::Allowed, None)).await.unwrap();
            assert_eq!(allowed, AppSettings { origin: origin.to_string(), write: AppState::Allowed, content: None, expires_in: None });
        }
    }

    #[tokio::test]
    async fn test_invalid_updates_change_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let service = service(&directory);
        for (origin, write, expires_in, status) in [
            ("my-app", AppState::Allowed, None, 400), ("null", AppState::Blocked, None, 400), ("https://my-app", AppState::Allowed, None, 400),
            ("http://localhost:18888", AppState::Allowed, None, 400), ("http://127.0.0.1", AppState::Allowed, None, 400),
            ("anttp://my-app", AppState::Undecided, None, 400), ("anttp://my-app", AppState::Allowed, Some(0), 400), ("anttp://my-app", AppState::Blocked, Some(60), 400),
            ("anttp://my-app", AppState::Allowed, Some(u64::MAX), 400),
            ("anttp://other", AppState::Allowed, None, 404), ("anttp://broken", AppState::Allowed, Some(60), 404),
        ] {
            let error = service.update(&update(origin, write, expires_in)).await.unwrap_err();
            assert_eq!(actix_web::ResponseError::status_code(&error), status, "{} {:?} {}", origin, write, error);
        }
        assert_eq!(service.apps(), []);
        // what can't be found can still be blocked
        service.update(&update("anttp://other", AppState::Blocked, None)).await.unwrap();
    }
}

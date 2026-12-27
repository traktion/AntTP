use std::time::Duration;
use anttp_permissions::{App, Origin, PermissionError as FileError, Permissions, State};
use mockall_double::double;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::reserved_host;
#[double]
use crate::service::resolver_service::ResolverService;

/// Whether an app may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AppState {
    Allowed,
    /// The user has to be asked. This is also the case once the name of an allowed app leads to other
    /// content, or its permission has run out.
    Undecided,
    /// The user has refused, so don't ask again.
    Blocked,
}

impl From<State> for AppState {
    fn from(state: State) -> Self {
        match state {
            State::Allowed => Self::Allowed,
            State::Undecided => Self::Undecided,
            State::Blocked => Self::Blocked,
        }
    }
}

/// The caller's own permission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AppPermission {
    /// The app, always as `anttp://<host>`, or `none` for a client that sends no `Origin`.
    #[schema(example = "anttp://my-app")]
    pub origin: String,
    pub state: AppState,
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionError {
    #[error("nothing was found at [{0}], so it can't be allowed")]
    NotFound(Origin),
    #[error(transparent)]
    File(#[from] FileError),
}

/// Which apps may write. See the `anttp-permissions` crate, which this gives the content behind names.
pub struct PermissionService {
    permissions: Permissions,
    resolver_service: ResolverService,
}

impl PermissionService {
    pub fn new(permissions: Permissions, resolver_service: ResolverService) -> Self {
        Self { permissions, resolver_service }
    }

    pub async fn state(&self, app: &App) -> State {
        self.permissions.state(app, || async {
            match app {
                App::Origin(origin) => self.resolver_service.resolve_site(origin.host()).await,
                App::NoOrigin => None,
            }
        }).await
    }

    /// Allows an app, for a limited time if `duration` is set. If its origin is a name, only what the
    /// name leads to now is allowed.
    pub async fn allow(&self, app: App, duration: Option<Duration>) -> Result<(), PermissionError> {
        let content = match &app {
            // what is opened by path can't be told apart, and AntTP's own pages (e.g. the Swagger UI)
            // and clients without an origin have no content on the network
            App::Origin(origin) if !origin.is_shared() && reserved_host::classify(origin.host()).is_none() =>
                Some(self.resolver_service.resolve_site(origin.host()).await.ok_or_else(|| PermissionError::NotFound(origin.clone()))?),
            _ => None,
        };
        Ok(self.permissions.allow(app, content, duration)?)
    }

    pub fn block(&self, app: App) -> Result<(), PermissionError> {
        Ok(self.permissions.block(app)?)
    }

    /// Makes an app undecided again.
    pub fn remove(&self, app: &App) -> Result<(), PermissionError> {
        Ok(self.permissions.remove(app)?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A service with no decisions. `my-app` leads to the address in the returned lock, if any.
    pub(crate) fn service(directory: &tempfile::TempDir, address: &str) -> (PermissionService, Arc<Mutex<Option<String>>>) {
        let content = Arc::new(Mutex::new(Some(address.to_string())));
        let mut resolver_service = ResolverService::default();
        let my_app = content.clone();
        resolver_service.expect_resolve_site().returning(move |host| if host == "my-app" { my_app.lock().unwrap().clone() } else { None });
        (PermissionService::new(Permissions::open(directory.path().join("permissions.json")).unwrap(), resolver_service), content)
    }

    fn app(origin: &str) -> App {
        origin.parse().unwrap()
    }

    #[tokio::test]
    async fn test_name_is_only_allowed_for_what_it_leads_to() {
        let directory = tempfile::tempdir().unwrap();
        let (service, content) = service(&directory, "1");
        service.allow(app("http://my-app"), None).await.unwrap();
        assert_eq!(service.state(&app("anttp://my-app")).await, State::Allowed);
        for changed in [Some("2".to_string()), None] {
            *content.lock().unwrap() = changed;
            assert_eq!(service.state(&app("anttp://my-app")).await, State::Undecided);
        }
        *content.lock().unwrap() = Some("2".to_string());
        service.allow(app("http://my-app"), None).await.unwrap();
        assert_eq!(service.state(&app("anttp://my-app")).await, State::Allowed);
    }

    #[tokio::test]
    async fn test_name_that_leads_nowhere_is_not_allowed_but_can_be_blocked() {
        let directory = tempfile::tempdir().unwrap();
        let (service, _) = service(&directory, "1");
        for duration in [None, Some(Duration::from_secs(60))] {
            assert!(matches!(service.allow(app("http://other"), duration).await, Err(PermissionError::NotFound(_))));
        }
        service.block(app("http://other")).unwrap();
        assert_eq!(service.state(&app("http://other")).await, State::Blocked);
        service.remove(&app("http://other")).unwrap();
        assert_eq!(service.state(&app("http://other")).await, State::Undecided);
    }

    #[tokio::test]
    async fn test_apps_with_no_content_of_their_own() {
        let directory = tempfile::tempdir().unwrap();
        let (service, _) = service(&directory, "1");
        for own in ["none", "anttp://swagger.anttp"] {
            service.allow(app(own), None).await.unwrap();
            assert_eq!(service.state(&app(own)).await, State::Allowed, "{}", own);
        }
        let shared = "http://localhost:18888";
        assert!(matches!(service.allow(app(shared), None).await, Err(PermissionError::File(FileError::Shared(_)))));
        service.allow(app(shared), Some(Duration::from_secs(60))).await.unwrap();
        assert_eq!(service.state(&app(shared)).await, State::Allowed);
    }
}

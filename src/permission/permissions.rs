use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use log::{error, info};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use actix_web::http::StatusCode;
use actix_web::HttpResponse;
use crate::permission::{App, OriginError};

const VERSION: u32 = 1;

/// Whether an app may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AppState {
    Allowed,
    /// The user has to be asked. This is also the case once the name of an allowed app has led to other
    /// content, or its permission has run out.
    Undecided,
    /// The user has refused, so don't ask again.
    Blocked,
}

/// An app, and what was decided about it. More settings can be added later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    /// Always as `anttp://<host>`, or `none` for clients that send no `Origin`.
    pub origin: String,
    pub write: AppState,
    /// The address that the app was allowed at, if its name could lead to another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Seconds until an app that is allowed for a limited time is undecided again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionError {
    #[error(transparent)]
    Origin(#[from] OriginError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("nothing was found at [{0}], or it can't be looked up now, so it can't be allowed")]
    NotFound(String),
    #[error("[{}] is shared by every app opened by path, so it can only be allowed for a limited time, with expires_in (--expires-in on the command line)", .0.origin())]
    Shared(App),
    #[error("[{0}] is not the address of an app, which is 64 lowercase hex characters")]
    Content(String),
    #[error("cannot use the permissions in [{}]: {}", .0.display(), .1)]
    File(PathBuf, io::Error),
}

impl actix_web::ResponseError for PermissionError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::Origin(_) | Self::Invalid(_) | Self::Shared(_) | Self::Content(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::File(..) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code()).json(serde_json::json!({ "error": self.to_string() }))
    }
}

/// What the user decided about an app, as it is saved. Unknown settings are refused, as they would be
/// lost when the file is next saved.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "write", rename_all = "lowercase", deny_unknown_fields)]
enum Decision {
    Allowed {
        /// The address of the app when it was allowed, if its origin can lead to another one later.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        /// When it runs out. A decision with a time limit is only kept in memory.
        #[serde(skip)]
        until: Option<SystemTime>,
    },
    Blocked {},
}

type Decisions = BTreeMap<App, Decision>;

/// The file. Each app is an object, so that it can be given more settings later.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPermissions {
    version: u32,
    apps: Decisions,
}

/// What the user has decided about each app. Decisions are kept in a file, except those with a time
/// limit, which end when AntTP stops.
#[derive(Debug)]
pub struct Permissions {
    path: PathBuf,
    decisions: Mutex<Decisions>,
}

impl Permissions {
    /// Reads the file at `path`. If there is none, every app is undecided, and it is created once
    /// there is a decision to save. Fails if it can't be read, rather than forget who is blocked.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PermissionError> {
        let path = path.into();
        match load(&path) {
            Ok(decisions) => Ok(Self { path, decisions: Mutex::new(decisions) }),
            Err(e) => Err(PermissionError::File(path, e)),
        }
    }

    /// Whether the app may write now.
    pub fn state(&self, app: &App) -> AppState {
        self.state_at(app, SystemTime::now())
    }

    fn state_at(&self, app: &App, now: SystemTime) -> AppState {
        state_of(self.decisions.lock().unwrap().get(app), now)
    }

    pub fn settings(&self, app: &App) -> AppSettings {
        settings_of(app, self.decisions.lock().unwrap().get(app), SystemTime::now())
    }

    /// Every app that is allowed or blocked.
    pub fn apps(&self) -> Vec<AppSettings> {
        let now = SystemTime::now();
        let decisions = self.decisions.lock().unwrap();
        decisions.iter().map(|(app, decision)| settings_of(app, Some(decision), now))
            .filter(|settings| settings.write != AppState::Undecided).collect()
    }

    /// Allows the app, for a limited time if `duration` is set. `content` is the address that its origin
    /// leads to now, which must be given if it could lead to another app later.
    pub fn allow(&self, app: App, content: Option<String>, duration: Option<Duration>) -> Result<(), PermissionError> {
        let until = match duration {
            Some(duration) => Some(SystemTime::now().checked_add(duration).ok_or(PermissionError::Invalid("the time limit is too long"))?),
            None => None,
        };
        let decision = Decision::Allowed { content, until };
        validate(&app, &decision)?;
        self.change(|decisions| { decisions.insert(app, decision); })
    }

    pub fn block(&self, app: App) -> Result<(), PermissionError> {
        self.change(|decisions| { decisions.insert(app, Decision::Blocked {}); })
    }

    /// Forgets what was decided about the app, so that it is undecided again.
    pub fn remove(&self, app: &App) -> Result<(), PermissionError> {
        self.change(|decisions| { decisions.remove(app); })
    }

    /// Told of the address of the content that is about to be served at a host. An app that was allowed
    /// with other content is undecided from then on, even if its name leads back to that content later:
    /// the pages that were served meanwhile may still be open.
    pub fn content_served(&self, host: &str, address: &str) {
        let Ok(app) = App::from_host(host) else { return };
        let mut decisions = self.decisions.lock().unwrap();
        if !matches!(decisions.get(&app), Some(Decision::Allowed { content: Some(allowed), .. }) if allowed != address) {
            return;
        }
        info!("[{}] now leads to [{}], so it has to be allowed again", app, address);
        decisions.remove(&app);
        // still not allowed if this fails. After a restart, it is until this content is next served
        if let Err(e) = save(&self.path, &decisions) {
            error!("cannot save that [{}] has to be allowed again, in [{}]: {}", app, self.path.display(), e);
        }
    }

    /// Makes a change, and saves it. If it can't be saved, it isn't made.
    fn change(&self, change: impl FnOnce(&mut Decisions)) -> Result<(), PermissionError> {
        let mut decisions = self.decisions.lock().unwrap();
        let mut changed = decisions.clone();
        change(&mut changed);
        save(&self.path, &changed).map_err(|e| PermissionError::File(self.path.clone(), e))?;
        *decisions = changed;
        Ok(())
    }
}

fn state_of(decision: Option<&Decision>, now: SystemTime) -> AppState {
    match decision {
        None => AppState::Undecided,
        Some(Decision::Blocked {}) => AppState::Blocked,
        Some(Decision::Allowed { until: Some(until), .. }) if *until <= now => AppState::Undecided,
        Some(Decision::Allowed { .. }) => AppState::Allowed,
    }
}

fn settings_of(app: &App, decision: Option<&Decision>, now: SystemTime) -> AppSettings {
    let mut settings = AppSettings { origin: app.origin(), write: state_of(decision, now), content: None, expires_in: None };
    if settings.write == AppState::Allowed && let Some(Decision::Allowed { content, until }) = decision {
        settings.content = content.clone();
        // rounded up, as it is still allowed
        settings.expires_in = until.map(|until| until.duration_since(now).unwrap_or_default().as_millis().div_ceil(1000) as u64);
    }
    settings
}

fn validate(app: &App, decision: &Decision) -> Result<(), PermissionError> {
    match decision {
        Decision::Allowed { until: None, .. } if app.is_shared() => Err(PermissionError::Shared(app.clone())),
        Decision::Allowed { content: Some(content), .. }
            if content.len() != 64 || !content.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => Err(PermissionError::Content(content.clone())),
        _ => Ok(()),
    }
}

fn load(path: &Path) -> io::Result<Decisions> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Decisions::new()),
        Err(e) => return Err(e),
    };
    let saved: SavedPermissions = serde_json::from_slice(&content)?;
    if saved.version != VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("it has version [{}], not [{}]", saved.version, VERSION)));
    }
    for (app, decision) in &saved.apps {
        validate(app, decision).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
    Ok(saved.apps)
}

fn save(path: &Path, decisions: &Decisions) -> io::Result<()> {
    let mut apps = decisions.clone();
    apps.retain(|_, decision| !matches!(decision, Decision::Allowed { until: Some(_), .. }));
    let content = serde_json::to_vec_pretty(&SavedPermissions { version: VERSION, apps })?;
    write_private_file(path, &content)
}

/// Replaces a file, which only the user's account can read. A crash leaves either the old one or the
/// new one.
pub(crate) fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".writing");
    let mut options = OpenOptions::new();
    // one left by a crash may have been given other permissions
    let _ = fs::remove_file(&temporary);
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(origin: &str) -> App {
        origin.parse().unwrap()
    }

    fn address(byte: u8) -> String {
        hex::encode([byte; 32])
    }

    fn open(directory: &tempfile::TempDir) -> Permissions {
        Permissions::open(directory.path().join("anttp/permissions.json")).unwrap()
    }

    #[test]
    fn test_decisions_are_kept_and_can_be_changed() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        assert_eq!(permissions.state(&app("http://a")), AppState::Undecided);
        permissions.allow(app("http://a"), Some(address(1)), None).unwrap();
        permissions.block(app("http://b")).unwrap();
        permissions.allow(App::without_origin(), None, None).unwrap();

        for permissions in [permissions, open(&directory)] {
            assert_eq!(permissions.state(&app("anttp://a")), AppState::Allowed);
            assert_eq!(permissions.state(&app("http://b")), AppState::Blocked);
            assert_eq!(permissions.state(&App::without_origin()), AppState::Allowed);
            assert_eq!(permissions.state(&app("http://c")), AppState::Undecided);
        }

        let permissions = open(&directory);
        permissions.remove(&app("http://b")).unwrap();
        permissions.block(app("anttp://a")).unwrap();
        for permissions in [permissions, open(&directory)] {
            assert_eq!(permissions.state(&app("http://b")), AppState::Undecided);
            assert_eq!(permissions.state(&app("http://a")), AppState::Blocked);
        }
    }

    #[test]
    fn test_app_has_to_be_allowed_again_once_other_content_is_served() {
        let directory = tempfile::tempdir().unwrap();
        for duration in [None, Some(Duration::from_secs(60))] {
            let permissions = open(&directory);
            permissions.allow(app("http://a"), Some(address(1)), duration).unwrap();
            permissions.allow(app("http://b"), None, duration).unwrap();
            permissions.block(app("http://c")).unwrap();
            // the same content, and other hosts
            for (host, byte) in [("a", 1), ("A:80", 1), ("a:8080", 2), ("www.a", 2), ("", 2), ("b", 2), ("c", 2)] {
                permissions.content_served(host, &address(byte));
                assert_eq!(permissions.state(&app("http://a")), AppState::Allowed, "{}", host);
            }
            permissions.content_served("a", &address(2));
            assert_eq!(permissions.state(&app("http://a")), AppState::Undecided);
            // the name leads back to what was allowed
            permissions.content_served("a", &address(1));
            assert_eq!(permissions.state(&app("http://a")), AppState::Undecided);
            assert_eq!(open(&directory).state(&app("http://a")), AppState::Undecided, "it is saved");
            assert_eq!(permissions.state(&app("http://b")), AppState::Allowed, "allowed with any content");
            assert_eq!(permissions.state(&app("http://c")), AppState::Blocked);
        }
    }

    #[test]
    fn test_app_has_to_be_allowed_again_even_if_that_cannot_be_saved() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        permissions.allow(app("http://a"), Some(address(1)), None).unwrap();
        fs::remove_dir_all(directory.path().join("anttp")).unwrap();
        fs::write(directory.path().join("anttp"), "").unwrap();
        permissions.content_served("a", &address(2));
        assert_eq!(permissions.state(&app("http://a")), AppState::Undecided);
    }

    #[test]
    fn test_time_limit_runs_out_and_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        // replaces an earlier decision, which doesn't come back
        permissions.block(app("http://a")).unwrap();
        permissions.allow(app("http://a"), None, Some(Duration::from_secs(900))).unwrap();

        let after = |seconds| SystemTime::now() + Duration::from_secs(seconds);
        assert_eq!(permissions.state_at(&app("http://a"), after(890)), AppState::Allowed);
        assert_eq!(permissions.state_at(&app("http://a"), after(901)), AppState::Undecided);
        assert_eq!(open(&directory).state(&app("http://a")), AppState::Undecided);

        assert!(matches!(permissions.allow(app("http://b"), None, Some(Duration::MAX)), Err(PermissionError::Invalid(_))));
    }

    #[test]
    fn test_shared_origin_needs_a_time_limit() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        let shared = app("http://localhost:18888");
        assert!(matches!(permissions.allow(shared.clone(), None, None), Err(PermissionError::Shared(_))));
        assert_eq!(permissions.state(&shared), AppState::Undecided);
        permissions.allow(shared.clone(), None, Some(Duration::from_secs(60))).unwrap();
        assert_eq!(permissions.state(&shared), AppState::Allowed);
    }

    #[test]
    fn test_change_that_cannot_be_saved_is_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        // a file where the directory should be
        fs::write(directory.path().join("anttp"), "").unwrap();
        assert!(matches!(permissions.allow(app("http://a"), None, None), Err(PermissionError::File(..))));
        assert_eq!(permissions.state(&app("http://a")), AppState::Undecided);
    }

    #[test]
    fn test_unreadable_file_is_refused_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("permissions.json");
        let with_app = |app: &str, decision: &str| format!(r#"{{"version":1,"apps":{{"{}":{}}}}}"#, app, decision);
        let allowed = r#"{"write":"allowed"}"#;
        fs::write(&path, with_app("a", allowed)).unwrap();
        assert_eq!(Permissions::open(&path).unwrap().state(&app("http://a")), AppState::Allowed);
        for content in ["".to_string(), "{".to_string(), r#"{"version":2,"apps":{}}"#.to_string(),
            // another form of an app that may have an entry already
            with_app("http://a", allowed), with_app("anttp://a", allowed), with_app("A", allowed), with_app("a:80", allowed),
            with_app("localhost:4200", allowed),
            with_app("a", r#"{"write":"maybe"}"#), with_app("a", "{}"),
            with_app("a", r#"{"write":"allowed","other":1}"#), with_app("a", r#"{"write":"blocked","other":1}"#),
            // a name, and an address in upper case, which never match what is served
            with_app("a", r#"{"write":"allowed","content":"a-v2"}"#),
            with_app("a", &format!(r#"{{"write":"allowed","content":"{}"}}"#, address(0xab).to_uppercase())),
        ] {
            fs::write(&path, &content).unwrap();
            assert!(matches!(Permissions::open(&path), Err(PermissionError::File(..))), "{}", content);
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_file_can_only_be_read_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        open(&directory).block(app("http://a")).unwrap();
        let mode = fs::metadata(directory.path().join("anttp/permissions.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

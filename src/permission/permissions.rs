use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use serde::{Deserialize, Serialize};
use crate::permission::App;

const VERSION: u32 = 1;

/// Whether an app may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Allowed,
    /// The user has not decided yet, or what they allowed has changed or run out.
    Undecided,
    Blocked,
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionError {
    #[error("[{0}] is shared by every app opened by path, so it can only be allowed for a limited time")]
    Shared(App),
    #[error("cannot use the permissions in [{}]: {}", .0.display(), .1)]
    File(PathBuf, io::Error),
}

#[derive(Clone, Debug, PartialEq)]
enum Decision {
    Allowed {
        /// The address of the app when it was allowed, if its origin can lead to another one later.
        content: Option<String>,
        /// Only kept in memory if set.
        until: Option<SystemTime>,
    },
    Blocked,
}

/// The file. Each app is an object, so that it can be given more settings later.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPermissions {
    version: u32,
    apps: BTreeMap<String, SavedApp>,
}

/// Unknown settings are refused, as they would be lost when the file is next saved.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedApp {
    write: SavedWrite,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SavedWrite {
    Allowed,
    Blocked,
}

/// What the user has decided about each app. Decisions are kept in a file, except those with a time
/// limit, which end when AntTP stops.
#[derive(Debug)]
pub struct Permissions {
    path: PathBuf,
    decisions: Mutex<HashMap<App, Decision>>,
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

    /// Whether the app may write now. `content` looks up the address that its origin leads to, and is
    /// only called if that decides it: an app is undecided again once it leads elsewhere, or nowhere.
    pub async fn state<F: Future<Output = Option<String>>>(&self, app: &App, content: impl FnOnce() -> F) -> State {
        self.state_at(app, content, SystemTime::now()).await
    }

    async fn state_at<F: Future<Output = Option<String>>>(&self, app: &App, content: impl FnOnce() -> F, now: SystemTime) -> State {
        // copied, so that the lock isn't held during the lookup
        let decision = self.decisions.lock().unwrap().get(app).cloned();
        match decision {
            None => State::Undecided,
            Some(Decision::Blocked) => State::Blocked,
            Some(Decision::Allowed { until: Some(until), .. }) if until <= now => State::Undecided,
            Some(Decision::Allowed { content: Some(allowed), .. }) if content().await.as_ref() != Some(&allowed) => State::Undecided,
            Some(Decision::Allowed { .. }) => State::Allowed,
        }
    }

    /// Allows the app, for a limited time if `duration` is set. `content` is the address that its origin
    /// leads to now, which must be given if it could lead to another app later.
    pub fn allow(&self, app: App, content: Option<String>, duration: Option<Duration>) -> Result<(), PermissionError> {
        if duration.is_none() && is_shared(&app) {
            return Err(PermissionError::Shared(app));
        }
        // a time too far away to be represented is no limit, so it ends now instead
        let until = duration.map(|duration| SystemTime::now().checked_add(duration).unwrap_or(SystemTime::UNIX_EPOCH));
        self.change(|decisions| { decisions.insert(app, Decision::Allowed { content, until }); })
    }

    pub fn block(&self, app: App) -> Result<(), PermissionError> {
        self.change(|decisions| { decisions.insert(app, Decision::Blocked); })
    }

    /// Forgets what was decided about the app, so that it is undecided again.
    pub fn remove(&self, app: &App) -> Result<(), PermissionError> {
        self.change(|decisions| { decisions.remove(app); })
    }

    /// Makes a change, and saves it. If it can't be saved, it isn't made.
    fn change(&self, change: impl FnOnce(&mut HashMap<App, Decision>)) -> Result<(), PermissionError> {
        let mut decisions = self.decisions.lock().unwrap();
        let mut changed = decisions.clone();
        change(&mut changed);
        save(&self.path, &changed).map_err(|e| PermissionError::File(self.path.clone(), e))?;
        *decisions = changed;
        Ok(())
    }
}

fn is_shared(app: &App) -> bool {
    matches!(app, App::Origin(origin) if origin.is_shared())
}

fn load(path: &Path) -> io::Result<HashMap<App, Decision>> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e),
    };
    let saved: SavedPermissions = serde_json::from_slice(&content)?;
    if saved.version != VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("it has version [{}], not [{}]", saved.version, VERSION)));
    }
    saved.apps.into_iter().map(|(app, saved)| {
        let app: App = app.parse().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if matches!(saved.write, SavedWrite::Allowed) && is_shared(&app) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, PermissionError::Shared(app)));
        }
        Ok((app, match saved.write {
            SavedWrite::Allowed => Decision::Allowed { content: saved.content, until: None },
            SavedWrite::Blocked => Decision::Blocked,
        }))
    }).collect()
}

/// Replaces the file, so that a crash leaves either the old one or the new one.
fn save(path: &Path, decisions: &HashMap<App, Decision>) -> io::Result<()> {
    let apps = decisions.iter().filter_map(|(app, decision)| {
        let saved = match decision {
            Decision::Allowed { until: Some(_), .. } => return None,
            Decision::Allowed { content, until: None } => SavedApp { write: SavedWrite::Allowed, content: content.clone() },
            Decision::Blocked => SavedApp { write: SavedWrite::Blocked, content: None },
        };
        Some((app.to_string(), saved))
    }).collect();
    let content = serde_json::to_vec_pretty(&SavedPermissions { version: VERSION, apps })?;

    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".writing");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(&content)?;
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

    fn open(directory: &tempfile::TempDir) -> Permissions {
        Permissions::open(directory.path().join("anttp/permissions.json")).unwrap()
    }

    async fn state(permissions: &Permissions, origin: &str, content: Option<&str>) -> State {
        permissions.state(&app(origin), || async { content.map(str::to_string) }).await
    }

    #[tokio::test]
    async fn test_decisions_are_kept_and_can_be_changed() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        assert_eq!(state(&permissions, "http://a", None).await, State::Undecided);
        permissions.allow(app("http://a"), Some("1".to_string()), None).unwrap();
        permissions.block(app("http://b")).unwrap();
        permissions.allow(App::NoOrigin, None, None).unwrap();

        for permissions in [permissions, open(&directory)] {
            assert_eq!(state(&permissions, "anttp://a", Some("1")).await, State::Allowed);
            assert_eq!(state(&permissions, "http://b", None).await, State::Blocked);
            assert_eq!(state(&permissions, "none", None).await, State::Allowed);
            assert_eq!(state(&permissions, "http://c", None).await, State::Undecided);
        }

        let permissions = open(&directory);
        permissions.remove(&app("http://b")).unwrap();
        permissions.block(app("anttp://a")).unwrap();
        for permissions in [permissions, open(&directory)] {
            assert_eq!(state(&permissions, "http://b", None).await, State::Undecided);
            assert_eq!(state(&permissions, "http://a", Some("1")).await, State::Blocked);
        }
    }

    #[tokio::test]
    async fn test_app_is_undecided_once_its_content_changes() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        permissions.allow(app("http://a"), Some("1".to_string()), None).unwrap();
        for (content, expected) in [(Some("2"), State::Undecided), (None, State::Undecided), (Some("1"), State::Allowed)] {
            assert_eq!(state(&permissions, "http://a", content).await, expected, "{:?}", content);
        }
    }

    #[tokio::test]
    async fn test_content_is_only_looked_up_if_it_decides() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        permissions.block(app("http://blocked")).unwrap();
        permissions.allow(app("http://localhost"), None, Some(Duration::from_secs(60))).unwrap();
        for (origin, expected) in [("http://undecided", State::Undecided), ("http://blocked", State::Blocked), ("http://localhost", State::Allowed)] {
            let state = permissions.state(&app(origin), || async { panic!("[{}] was looked up", origin) }).await;
            assert_eq!(state, expected);
        }
    }

    #[tokio::test]
    async fn test_time_limit_runs_out_and_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        // replaces an earlier decision, which doesn't come back
        permissions.block(app("http://a")).unwrap();
        permissions.allow(app("http://a"), None, Some(Duration::from_secs(900))).unwrap();

        let after = |seconds| SystemTime::now() + Duration::from_secs(seconds);
        assert_eq!(permissions.state_at(&app("http://a"), || async { None }, after(890)).await, State::Allowed);
        assert_eq!(permissions.state_at(&app("http://a"), || async { None }, after(901)).await, State::Undecided);
        assert_eq!(state(&open(&directory), "http://a", None).await, State::Undecided);

        permissions.allow(app("http://a"), None, Some(Duration::MAX)).unwrap();
        assert_eq!(state(&permissions, "http://a", None).await, State::Undecided);
    }

    #[tokio::test]
    async fn test_shared_origin_needs_a_time_limit() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        let shared = "http://localhost:18888";
        assert!(matches!(permissions.allow(app(shared), None, None), Err(PermissionError::Shared(_))));
        assert_eq!(state(&permissions, shared, None).await, State::Undecided);
        permissions.allow(app(shared), None, Some(Duration::from_secs(60))).unwrap();
        assert_eq!(state(&permissions, shared, None).await, State::Allowed);
    }

    #[tokio::test]
    async fn test_change_that_cannot_be_saved_is_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let permissions = open(&directory);
        // a file where the directory should be
        fs::write(directory.path().join("anttp"), "").unwrap();
        assert!(matches!(permissions.allow(app("http://a"), None, None), Err(PermissionError::File(..))));
        assert_eq!(state(&permissions, "http://a", None).await, State::Undecided);
    }

    #[test]
    fn test_unreadable_file_is_refused_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("permissions.json");
        for content in ["", "{", r#"{"version":2,"apps":{}}"#, r#"{"version":1,"apps":{"null":{"write":"allowed"}}}"#,
            r#"{"version":1,"apps":{"anttp://a":{"write":"maybe"}}}"#,
            r#"{"version":1,"apps":{"anttp://localhost:4200":{"write":"allowed"}}}"#, r#"{"version":1,"apps":{"anttp://a":{"write":"allowed","other":1}}}"#] {
            fs::write(&path, content).unwrap();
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

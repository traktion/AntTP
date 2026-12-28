use std::fmt::{Display, Formatter};
use std::net::Ipv4Addr;
use std::str::FromStr;
use serde::{Deserialize, Serialize};

/// The key of the clients that send no `Origin`. No host can have it, while an app could be named `none`.
const NO_ORIGIN: &str = "(none)";
const DEFAULT_PORT: &str = "80";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("[{0}] is not the origin of an app, e.g. anttp://my-app")]
pub struct OriginError(String);

/// Who sent a request: the host of its origin, with the port if it is not the default one.
///
/// The scheme is left out, as chromium-anttp can send `http://<host>` or `anttp://<host>` for one app.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct App(String);

impl App {
    /// Every client that sends no `Origin`, e.g. curl. Browsers send one with every write.
    pub fn without_origin() -> Self {
        Self(NO_ORIGIN.to_string())
    }

    /// Parses a host, with or without a port, as in the `Host` header.
    pub fn from_host(host_and_port: &str) -> Result<Self, OriginError> {
        let error = || OriginError(host_and_port.to_string());
        let authority = host_and_port.to_ascii_lowercase();
        let (host, port) = match authority.strip_prefix('[') {
            Some(rest) => {
                let end = rest.find(']').ok_or_else(error)? + 2;
                let is_address = |c: char| c.is_ascii_hexdigit() || c == ':' || c == '.';
                if end == 2 || !authority[1..end - 1].chars().all(is_address) {
                    return Err(error());
                }
                let (host, port) = authority.split_at(end);
                (host, if port.is_empty() { None } else { Some(port.strip_prefix(':').ok_or_else(error)?) })
            }
            None => {
                let (host, port) = authority.split_once(':').map_or((authority.as_str(), None), |(host, port)| (host, Some(port)));
                if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')) {
                    return Err(error());
                }
                (host, port)
            }
        };
        Ok(Self(match port {
            None | Some(DEFAULT_PORT) => host.to_string(),
            // as browsers write it, so that one app can't have two entries
            Some(port) if port.parse::<u16>().is_ok_and(|number| number.to_string() == port) => authority,
            Some(_) => return Err(error()),
        }))
    }

    /// Parses the origin of an app as the user gives it, which is what [`Self::origin`] returns.
    pub fn from_origin(origin: &str) -> Result<Self, OriginError> {
        if origin == "none" { Ok(Self::without_origin()) } else { origin.parse() }
    }

    /// The host that serves the app, with the port if it is not the default one.
    pub fn host(&self) -> Option<&str> {
        (self.0 != NO_ORIGIN).then_some(self.0.as_str())
    }

    /// The origin to show the user, in one form whichever scheme was sent. `none` if there is none.
    pub fn origin(&self) -> String {
        if self.0 == NO_ORIGIN { "none".to_string() } else { format!("anttp://{}", self.0) }
    }

    /// Whether many apps can have this origin: they are opened by a path on AntTP's own address, e.g.
    /// `http://localhost:18888/<address>/`.
    pub fn is_shared(&self) -> bool {
        let name = self.0.split(':').next().unwrap_or_default();
        self.0.starts_with('[') || name == "localhost" || name.parse::<Ipv4Addr>().is_ok()
    }
}

impl FromStr for App {
    type Err = OriginError;

    /// Parses an `Origin` header. Those with no host (`null`), or of another scheme, are refused.
    fn from_str(origin: &str) -> Result<Self, Self::Err> {
        let error = || OriginError(origin.to_string());
        let (scheme, host) = origin.split_once("://").ok_or_else(error)?;
        if !["http", "anttp"].iter().any(|allowed| scheme.eq_ignore_ascii_case(allowed)) {
            return Err(error());
        }
        Self::from_host(host).map_err(|_| error())
    }
}

/// Reads a key as it is saved. Any other form of it is refused, or one app could have two entries.
impl TryFrom<String> for App {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        if key == NO_ORIGIN {
            return Ok(Self::without_origin());
        }
        match Self::from_host(&key) {
            Ok(app) if app.0 == key => Ok(app),
            Ok(app) => Err(format!("[{}] must be written as [{}]", key, app.0)),
            Err(_) => Err(format!("[{}] is not the host of an app, e.g. my-app", key)),
        }
    }
}

impl From<App> for String {
    fn from(app: App) -> Self {
        app.0
    }
}

impl Display for App {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_both_schemes_are_the_same_app() {
        let app: App = "anttp://my-app".parse().unwrap();
        for same in ["http://my-app", "http://my-app:80", "HTTP://My-App", "anttp://my-app:80"] {
            assert_eq!(same.parse::<App>().unwrap(), app, "{}", same);
        }
        assert_eq!((app.to_string().as_str(), App::from_host("My-App:80").unwrap()), ("my-app", app.clone()));
        for other in ["http://my-app:8080", "http://blog.my-app", "http://my-app.", "http://my-ap"] {
            assert_ne!(other.parse::<App>().unwrap(), app, "{}", other);
        }
    }

    #[test]
    fn test_invalid_origins_are_refused() {
        for invalid in ["", "null", "none", "(none)", "http://(none)", "my-app", "https://my-app", "file://", "http://", "http://:80", "http://my-app/", "http://my-app/path",
            "http://user@my-app", "http://*", "http://my app", "http://my-app:", "http://my-app:080", "http://my-app:99999", "http://my-app:80:80",
            "http://my-app, http://other", "http://caf\u{e9}", "http://[::1", "http://[]", "http://[::1]80", "http://[x]", " http://my-app", "http://http://my-app"] {
            assert!(invalid.parse::<App>().is_err(), "{}", invalid);
        }
    }

    #[test]
    fn test_origins_shared_by_many_apps() {
        for shared in ["http://localhost:18888", "http://localhost", "http://127.0.0.1:18888", "http://192.168.1.2", "http://[::1]:18888", "http://[::1]"] {
            assert!(shared.parse::<App>().unwrap().is_shared(), "{}", shared);
        }
        for own in ["http://my-app", "http://my-app.localhost:18888", "http://localhost.my-app", "http://1.2.3"] {
            assert!(!own.parse::<App>().unwrap().is_shared(), "{}", own);
        }
        assert!(!App::without_origin().is_shared());
        assert_eq!((App::without_origin().origin().as_str(), "http://none".parse::<App>().unwrap().origin().as_str()), ("none", "anttp://none"));
    }

    #[test]
    fn test_key_has_one_form() {
        for key in ["(none)", "none", "my-app", "localhost:4200", "[::1]:4200"] {
            assert_eq!(App::try_from(key.to_string()).unwrap().to_string(), key);
        }
        assert_ne!("http://none".parse::<App>().unwrap(), App::without_origin());
        for other_form in ["http://my-app", "anttp://my-app", "My-App", "my-app:80", "null/", ""] {
            assert!(App::try_from(other_form.to_string()).is_err(), "{}", other_form);
        }
    }
}

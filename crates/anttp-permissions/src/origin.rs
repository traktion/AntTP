use std::fmt::{Display, Formatter};
use std::net::Ipv4Addr;
use std::str::FromStr;

/// How the clients that send no `Origin` are written, e.g. in the file of permissions.
const NO_ORIGIN: &str = "none";
const DEFAULT_PORT: &str = "80";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("[{0}] is not the origin of an app, e.g. anttp://my-app")]
pub struct OriginError(String);

/// The origin of an app: its host, and its port if it is not the default one.
///
/// `http://<host>` and `anttp://<host>` are the same app, as chromium-anttp can send either.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin(String);

impl Origin {
    /// The host, with its port if it is not the default one.
    pub fn host(&self) -> &str {
        &self.0
    }

    /// Whether many apps can have this origin: they are opened by a path on AntTP's own address, e.g.
    /// `http://localhost:18888/<address>/`.
    pub fn is_shared(&self) -> bool {
        let name = self.0.split(':').next().unwrap_or_default();
        self.0.starts_with('[') || name == "localhost" || name.parse::<Ipv4Addr>().is_ok()
    }
}

impl FromStr for Origin {
    type Err = OriginError;

    /// Parses an `Origin` header. Those with no host (`null`), or of another scheme, are refused.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let error = || OriginError(value.to_string());
        let lower_case = value.to_ascii_lowercase();
        let authority = lower_case.strip_prefix("http://").or_else(|| lower_case.strip_prefix("anttp://")).ok_or_else(error)?;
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
                let (host, port) = authority.split_once(':').map_or((authority, None), |(host, port)| (host, Some(port)));
                if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')) {
                    return Err(error());
                }
                (host, port)
            }
        };
        Ok(Self(match port {
            None | Some(DEFAULT_PORT) => host.to_string(),
            // as browsers write it, so that one app can't have two entries
            Some(port) if port.parse::<u16>().is_ok_and(|number| number.to_string() == port) => authority.to_string(),
            Some(_) => return Err(error()),
        }))
    }
}

impl Display for Origin {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "anttp://{}", self.0)
    }
}

/// Who sent a request.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum App {
    Origin(Origin),
    /// Every client that sends no `Origin`, e.g. curl. Browsers send one with every write.
    NoOrigin,
}

impl FromStr for App {
    type Err = OriginError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == NO_ORIGIN { Ok(App::NoOrigin) } else { value.parse().map(App::Origin) }
    }
}

impl Display for App {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            App::Origin(origin) => origin.fmt(f),
            App::NoOrigin => f.write_str(NO_ORIGIN),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_both_schemes_are_the_same_app() {
        let app: Origin = "anttp://my-app".parse().unwrap();
        for same in ["http://my-app", "http://my-app:80", "HTTP://My-App", "anttp://my-app:80"] {
            assert_eq!(same.parse::<Origin>().unwrap(), app, "{}", same);
        }
        assert_eq!((app.to_string().as_str(), app.host()), ("anttp://my-app", "my-app"));
        for other in ["http://my-app:8080", "http://blog.my-app", "http://my-app.", "http://my-ap"] {
            assert_ne!(other.parse::<Origin>().unwrap(), app, "{}", other);
        }
    }

    #[test]
    fn test_invalid_origins_are_refused() {
        for invalid in ["", "null", "none", "my-app", "https://my-app", "file://", "http://", "http://:80", "http://my-app/", "http://my-app/path",
            "http://user@my-app", "http://*", "http://my app", "http://my-app:", "http://my-app:080", "http://my-app:99999", "http://my-app:80:80",
            "http://my-app, http://other", "http://caf\u{e9}", "http://[::1", "http://[]", "http://[::1]80", "http://[x]", " http://my-app"] {
            assert!(invalid.parse::<Origin>().is_err(), "{}", invalid);
        }
    }

    #[test]
    fn test_origins_shared_by_many_apps() {
        for shared in ["http://localhost:18888", "http://localhost", "http://127.0.0.1:18888", "http://192.168.1.2", "http://[::1]:18888", "http://[::1]"] {
            assert!(shared.parse::<Origin>().unwrap().is_shared(), "{}", shared);
        }
        for own in ["http://my-app", "http://my-app.localhost:18888", "http://localhost.my-app", "http://1.2.3"] {
            assert!(!own.parse::<Origin>().unwrap().is_shared(), "{}", own);
        }
    }

    #[test]
    fn test_app_is_read_as_it_is_written() {
        for app in ["none", "anttp://my-app", "anttp://localhost:4200", "anttp://[::1]:4200"] {
            assert_eq!(app.parse::<App>().unwrap().to_string(), app);
        }
        assert_eq!("none".parse::<App>().unwrap(), App::NoOrigin);
    }
}

//! The rules for PNR names, shared by resolving them and by managing their zones.
//!
//! A zone is always the last label of a name, and owns every name beneath it: `blog.mysite` is the
//! record `blog` of the zone `mysite`, whoever registers a zone called `blog`.

use std::collections::HashSet;
use std::fmt;
use once_cell::sync::Lazy;
use crate::reserved_host;

/// Limit of a label, so that a zone name can never be confused with an address (64 hex characters).
const MAX_LABEL_LENGTH: usize = 63;
/// Limit of a whole name. Browsers can't store data for longer hosts.
const MAX_NAME_LENGTH: usize = 247;

static DNS_TLDS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    include_str!("reserved_tlds.txt").lines().filter(|line| !line.is_empty() && !line.starts_with('#')).collect()
});

/// A valid name, in lowercase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PnrName {
    pub zone: String,
    /// Key of a record in the zone. Empty for the bare name of the zone.
    pub record: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PnrNameError {
    Malformed(String),
    /// The zone can't belong to anyone, so nothing in it exists.
    Reserved(String),
}

impl fmt::Display for PnrNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PnrNameError::Malformed(name) => write!(f,
                "Invalid PNR name [{}]: use letters, digits or '-' in each label between dots, with 1-{} characters, not starting or ending with '-', and {} characters at most in all",
                name, MAX_LABEL_LENGTH, MAX_NAME_LENGTH),
            PnrNameError::Reserved(zone) => write!(f,
                "PNR zone [{}] is reserved: AntTP's own names, localhost and DNS top level domains can't be zones, but can be records of a zone", zone),
        }
    }
}

impl PnrName {
    pub fn parse(name: &str) -> Result<Self, PnrNameError> {
        if name.len() > MAX_NAME_LENGTH || !name.split('.').all(is_label) {
            return Err(PnrNameError::Malformed(name.to_string()));
        }
        let name = name.to_ascii_lowercase();
        let (record, zone) = name.rsplit_once('.').unwrap_or(("", &name));
        if is_reserved_zone(zone) {
            return Err(PnrNameError::Reserved(zone.to_string()));
        }
        Ok(PnrName { zone: zone.to_string(), record: record.to_string() })
    }

    /// Whether this is the name of a zone, rather than of a record in one.
    pub fn is_zone(&self) -> bool {
        self.record.is_empty()
    }

    /// Key in the zone of a record beneath this name: `a` beneath `b.mysite` is the record `a.b`.
    pub fn record_key(&self, key: &str) -> String {
        match (key, self.record.as_str()) {
            (key, "") => key.to_string(),
            ("", record) => record.to_string(),
            (key, record) => format!("{}.{}", key, record),
        }
    }
}

/// The key of a record as it is stored: in lowercase, as hosts are.
pub fn normalise_record_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if !key.is_empty() && key.split('.').any(str::is_empty) {
        return Err(format!("Invalid PNR record '{}': it has an empty label", key));
    }
    Ok(key.to_ascii_lowercase())
}

fn is_label(label: &str) -> bool {
    (1..=MAX_LABEL_LENGTH).contains(&label.len())
        && !label.starts_with('-') && !label.ends_with('-')
        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether nobody can own the zone. Its name must be in lowercase.
fn is_reserved_zone(zone: &str) -> bool {
    reserved_host::is_reserved_name(zone)
        // removed from hosts, as `<name>.localhost` reaches AntTP without a proxy
        || zone == "localhost"
        // country codes, including any added later
        || (zone.len() == 2 && zone.bytes().all(|b| b.is_ascii_alphabetic()))
        || DNS_TLDS.contains(zone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(zone: &str, record: &str) -> PnrName {
        PnrName { zone: zone.to_string(), record: record.to_string() }
    }

    #[test]
    fn test_zone_is_the_last_label() {
        assert_eq!(PnrName::parse("mysite").unwrap(), name("mysite", ""));
        assert_eq!(PnrName::parse("blog.mysite").unwrap(), name("mysite", "blog"));
        assert_eq!(PnrName::parse("a.b.mysite").unwrap(), name("mysite", "a.b"));
        assert_eq!(PnrName::parse("Blog.MySite").unwrap(), name("mysite", "blog"));
    }

    #[test]
    fn test_malformed_names() {
        for malformed in ["", ".", "mysite.", ".mysite", "a..mysite", "-a", "a-", "-a.mysite", "a-.mysite", "a.-mysite", "my_site", "my site", "café", "mysite:80"] {
            assert_eq!(PnrName::parse(malformed), Err(PnrNameError::Malformed(malformed.to_string())));
        }
    }

    #[test]
    fn test_length_is_limited_by_label_and_in_all() {
        let label = "a".repeat(63);
        assert!(PnrName::parse(&label).is_ok());
        // an address is not a name, nor a record of one
        assert!(PnrName::parse(&"a".repeat(64)).is_err());
        assert!(PnrName::parse(&format!("{}.mysite", "a".repeat(64))).is_err());

        let longest = format!("{0}.{0}.{0}.{1}", label, "b".repeat(247 - 3 * 64));
        assert_eq!(longest.len(), 247);
        assert!(PnrName::parse(&longest).is_ok());
        assert!(PnrName::parse(&format!("{}b", longest)).is_err());
    }

    #[test]
    fn test_reserved_names_are_not_zones_but_can_be_records() {
        for reserved in ["api", "anttp", "localhost", "uk", "zz", "com", "app", "museum", "COM"] {
            for in_zone in [reserved.to_string(), format!("mysite.{}", reserved)] {
                assert_eq!(PnrName::parse(&in_zone), Err(PnrNameError::Reserved(reserved.to_lowercase())));
            }
            assert_eq!(PnrName::parse(&format!("{}.mysite", reserved)).unwrap(), name("mysite", &reserved.to_lowercase()));
        }
        for allowed in ["a", "a1", "42", "comx", "mysite"] {
            assert!(PnrName::parse(allowed).is_ok(), "{}", allowed);
        }
    }

    #[test]
    fn test_reserved_tlds_are_in_the_format() {
        assert_eq!(DNS_TLDS.len(), 1036);
        assert!(DNS_TLDS.iter().all(|tld| tld.len() > 2 && is_label(tld) && *tld == tld.to_lowercase()));
    }

    #[test]
    fn test_record_key_beneath_a_name() {
        assert_eq!(name("mysite", "").record_key("a"), "a");
        assert_eq!(name("mysite", "").record_key(""), "");
        assert_eq!(name("mysite", "b").record_key("a"), "a.b");
        assert_eq!(name("mysite", "b").record_key(""), "b");
    }

    #[test]
    fn test_normalise_record_key() {
        assert_eq!(normalise_record_key(" WWW ").unwrap(), "www");
        assert_eq!(normalise_record_key("").unwrap(), "");
        for invalid in [".", "a.", ".a", "a..b"] {
            assert!(normalise_record_key(invalid).is_err(), "{}", invalid);
        }
    }
}

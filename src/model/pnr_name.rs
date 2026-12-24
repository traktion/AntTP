//! The format of names and seeds, shared by the APIs, the resolver and the configuration.
//!
//! The name of a zone or a pointer, and a seed, have one format, which is valid in a URL, so that a name
//! means the same in a browser and in the APIs. See [`parse_name`].
//!
//! A zone is always the last label of a PNR name, and owns every name beneath it: `blog.mysite` is the
//! record `blog` of the zone `mysite`, whoever registers a zone called `blog`.

use std::collections::HashSet;
use std::fmt;
use once_cell::sync::Lazy;
use crate::reserved_host;

/// Limit of a label, so that a zone name can never be confused with an address (64 hex characters).
const MAX_LABEL_LENGTH: usize = 63;
/// Limit of a whole name. Browsers can't store data for longer hosts.
const MAX_NAME_LENGTH: usize = 247;

/// Not DNS top level domains, but set aside for other uses: devices on the local network (mDNS), testing,
/// private networks and Tor.
const SPECIAL_USE_NAMES: [&str; 4] = ["local", "test", "internal", "onion"];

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

/// Why a name or seed is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PnrNameError {
    /// The name, and the rule that it breaks.
    Malformed(String, &'static str),
    /// Nobody can own the name, so nothing in it exists.
    Reserved(String),
}

impl fmt::Display for PnrNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PnrNameError::Malformed(name, rule) => write!(f, "Invalid name or seed [{}]: {}", name, rule),
            PnrNameError::Reserved(name) => write!(f,
                "Invalid name or seed [{}]: it is reserved, as AntTP's own names, DNS top level domains, and names with another use such as localhost and local are. It can still be a record of a zone", name),
        }
    }
}

impl std::error::Error for PnrNameError {}

/// The name of a zone or a pointer, or a seed, in lowercase as a browser would send it. It is a
/// [label](parse_label) that is not a number, as `123` is an IP address in a URL, and is not reserved.
pub fn parse_name(name: &str) -> Result<String, PnrNameError> {
    let malformed = |rule| PnrNameError::Malformed(name.to_string(), rule);
    let label = parse_label(name).map_err(malformed)?;
    let is_hex_number = label.strip_prefix("0x").is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if is_hex_number || label.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed("it must not be a number"));
    }
    if is_reserved_name(&label) {
        return Err(PnrNameError::Reserved(label));
    }
    Ok(label)
}

/// A part of a host between dots, in lowercase, or the rule that it breaks.
fn parse_label(label: &str) -> Result<String, &'static str> {
    if label.is_empty() {
        return Err("it must not be empty, or have an empty part between dots");
    }
    if !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("only the letters a-z, digits and '-' can be used");
    }
    if label.len() == 64 && label.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("it is an address, as it is 64 hex characters");
    }
    if label.len() > MAX_LABEL_LENGTH {
        return Err("it must have 63 characters at most");
    }
    if label.starts_with('-') || label.ends_with('-') {
        return Err("it must not start or end with '-'");
    }
    // e.g. xn--, which is used for encoded names
    if label.get(2..4) == Some("--") {
        return Err("it must not have '--' as its 3rd and 4th characters");
    }
    Ok(label.to_ascii_lowercase())
}

impl PnrName {
    pub fn parse(name: &str) -> Result<Self, PnrNameError> {
        let malformed = |rule| PnrNameError::Malformed(name.to_string(), rule);
        if name.len() > MAX_NAME_LENGTH {
            return Err(malformed("it must have 247 characters at most in all"));
        }
        let (record, zone) = name.rsplit_once('.').map_or((None, name), |(record, zone)| (Some(record), zone));
        let record = record.map(parse_labels).transpose().map_err(malformed)?.unwrap_or_default();
        Ok(PnrName { zone: parse_name(zone)?, record })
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

/// The key of a record as it is stored: in lowercase, as hosts are. It is empty for the bare name of the
/// zone. Its labels may be numbers or reserved names, as only the last label of a host can't be.
pub fn normalise_record_key(key: &str) -> Result<String, String> {
    if key.is_empty() {
        return Ok(String::new());
    }
    parse_labels(key).map_err(|rule| format!("Invalid PNR record '{}': {}", key, rule))
}

fn parse_labels(labels: &str) -> Result<String, &'static str> {
    Ok(labels.split('.').map(parse_label).collect::<Result<Vec<_>, _>>()?.join("."))
}

/// Whether nobody can own the name, which must be in lowercase.
fn is_reserved_name(zone: &str) -> bool {
    reserved_host::is_reserved_name(zone)
        // values of `x-data-seed` with a meaning of their own
        || zone == "personal" || zone == "resolver"
        // removed from hosts, as `<name>.localhost` reaches AntTP without a proxy
        || zone == "localhost"
        || SPECIAL_USE_NAMES.contains(&zone)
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
            assert!(matches!(PnrName::parse(malformed), Err(PnrNameError::Malformed(..))), "{}", malformed);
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
        for reserved in ["api", "anttp", "localhost", "local", "test", "internal", "onion", "personal", "resolver", "uk", "zz", "com", "app", "museum", "COM"] {
            for in_zone in [reserved.to_string(), format!("mysite.{}", reserved)] {
                assert_eq!(PnrName::parse(&in_zone), Err(PnrNameError::Reserved(reserved.to_lowercase())));
            }
            assert_eq!(PnrName::parse(&format!("{}.mysite", reserved)).unwrap(), name("mysite", &reserved.to_lowercase()));
        }
        for allowed in ["a", "a1", "4x", "comx", "locals", "mysite"] {
            assert!(PnrName::parse(allowed).is_ok(), "{}", allowed);
        }
    }

    #[test]
    fn test_reserved_tlds_are_in_the_format() {
        assert_eq!(DNS_TLDS.len(), 1036);
        assert!(DNS_TLDS.iter().all(|tld| tld.len() > 2 && parse_label(tld).as_deref() == Ok(*tld)));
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
        assert_eq!(normalise_record_key("WWW").unwrap(), "www");
        assert_eq!(normalise_record_key("").unwrap(), "");
        for key in ["uk", "2026", "0x1f", "personal", "v1.rest"] {
            assert_eq!(normalise_record_key(key).unwrap(), key);
        }
        for invalid in [".", "a.", ".a", "a..b", " www ", "_dmarc", "-a", "xn--caf-dma", "caf\u{e9}", &"a".repeat(64)] {
            assert!(normalise_record_key(invalid).is_err(), "{}", invalid);
        }
    }

    #[test]
    fn test_name_format() {
        for (name, parsed) in [("my-recipes", "my-recipes"), ("My-Recipes", "my-recipes"), ("a", "a"), ("1a", "1a"), ("a--b", "a--b"),
                               ("0x1g", "0x1g"), ("1-2", "1-2"), ("anttp-resolver-v1", "anttp-resolver-v1")] {
            assert_eq!(parse_name(name).unwrap(), parsed);
        }
        for (name, rule) in [
            ("", "empty"), ("my.recipes", "only the letters"), ("my recipes", "only the letters"), (" my-recipes", "only the letters"),
            ("my_recipes", "only the letters"), ("caf\u{e9}", "only the letters"), ("-a", "start or end"), ("a-", "start or end"),
            ("xn--caf-dma", "3rd and 4th"), ("ab--c", "3rd and 4th"), ("123", "a number"), ("0x1f", "a number"), ("0X1F", "a number"), ("0x", "a number"),
            (&"ab".repeat(32), "is an address"), (&"AB".repeat(32), "is an address"), (&"z".repeat(64), "63 characters"),
            ("com", "reserved"), ("uk", "reserved"), ("Personal", "reserved"), ("resolver", "reserved"),
        ] {
            let error = parse_name(name).unwrap_err().to_string();
            assert!(error.contains(rule), "[{}] {}", name, error);
        }
    }
}

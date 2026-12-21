#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
use actix_web::HttpRequest;
use crate::error::CreateError;

pub mod archive_controller;
pub mod pointer_controller;
pub mod file_controller;
pub mod chunk_controller;
pub mod public_data_controller;
pub mod command_controller;
pub mod connect_controller;
pub mod pnr_controller;
pub mod resolver_controller;
pub mod crypto_controller;
pub mod identity_controller;

#[derive(Clone,Debug)]
pub enum StoreType {
    Memory,
    Disk,
    Network
}

impl PartialEq for StoreType {
    fn eq(&self, other: &Self) -> bool {
        match other {
            StoreType::Memory => matches!(self, StoreType::Memory),
            StoreType::Disk => matches!(self, StoreType::Disk),
            StoreType::Network => matches!(self, StoreType::Network),
        }
    }
}

impl From<String> for StoreType {
    fn from(s: String) -> Self {
        match s.to_lowercase().as_str() {
            "memory" => StoreType::Memory,
            "disk" => StoreType::Disk,
            _ => StoreType::Network
        }
    }
}

fn get_store_type(request: &HttpRequest) -> StoreType {
    StoreType::from(
        match request.headers().get("x-store-type") {
            Some(x_store_type) => x_store_type.to_str().unwrap_or("").to_string(),
            None => "".to_string()
        }
    )
}

/// Seed of the key that owns a named pointer.
#[derive(Clone,Debug,PartialEq)]
pub enum DataSeed {
    Personal,
    Resolver,
    Custom(String),
}

impl TryFrom<String> for DataSeed {
    type Error = CreateError;

    /// Spaces around a seed are refused. They are lost from HTTP headers, so the seed would give another
    /// key there, and `personal` with a stray space would be a custom seed that is easy to guess.
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.trim() != s {
            return Err(CreateError::InvalidData("data seed must not start or end with spaces".to_string()));
        }
        Ok(match s.to_lowercase().as_str() {
            "resolver" => DataSeed::Resolver,
            "personal" | "" => DataSeed::Personal,
            // not the lowercased value, as the case of a seed matters
            _ => DataSeed::Custom(s)
        })
    }
}

impl DataSeed {
    /// The seed that chooses the namespace of a PNR name. Unlike for pointers, it is the public one
    /// if none is given.
    pub fn for_pnr(seed: Option<String>) -> Result<Self, CreateError> {
        match seed {
            Some(seed) if !seed.is_empty() => DataSeed::try_from(seed),
            _ => Ok(DataSeed::Resolver),
        }
    }
}

/// A seed that can't be read is refused, as falling back to another one would use the wrong key.
fn data_seed_header(request: &HttpRequest) -> Result<Option<String>, CreateError> {
    request.headers().get("x-data-seed")
        .map(|header_value| std::str::from_utf8(header_value.as_bytes()).map(str::to_string))
        .transpose()
        .map_err(|_| CreateError::InvalidData("x-data-seed must be UTF-8".to_string()))
}

fn data_seed(request: &HttpRequest) -> Result<DataSeed, CreateError> {
    DataSeed::try_from(data_seed_header(request)?.unwrap_or_default())
}

fn pnr_data_seed(request: &HttpRequest) -> Result<DataSeed, CreateError> {
    DataSeed::for_pnr(data_seed_header(request)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_type_eq() {
        assert_eq!(StoreType::Memory == StoreType::Memory, true);
        assert_eq!(StoreType::Memory == StoreType::Disk, false);
        assert_eq!(StoreType::Memory == StoreType::Network, false);

        assert_eq!(StoreType::Disk == StoreType::Disk, true);
        assert_eq!(StoreType::Disk == StoreType::Memory, false);
        assert_eq!(StoreType::Disk == StoreType::Network, false);

        assert_eq!(StoreType::Network == StoreType::Network, true);
        assert_eq!(StoreType::Network == StoreType::Memory, false);
        assert_eq!(StoreType::Network == StoreType::Disk, false);
    }

    #[test]
    fn test_cache_type_from_string() {
        assert_eq!(StoreType::from("memory".to_string()), StoreType::Memory);
        assert_eq!(StoreType::from("disk".to_string()), StoreType::Disk);
        assert_eq!(StoreType::from("network".to_string()), StoreType::Network);
        assert_eq!(StoreType::from("other".to_string()), StoreType::Network);
        assert_eq!(StoreType::from("".to_string()), StoreType::Network);
    }

    #[test]
    fn test_get_store_type() {
        use actix_web::test::TestRequest;

        let req = TestRequest::default()
            .insert_header(("x-store-type", "memory"))
            .to_http_request();
        assert_eq!(get_store_type(&req), StoreType::Memory);

        let req = TestRequest::default()
            .insert_header(("x-store-type", "disk"))
            .to_http_request();
        assert_eq!(get_store_type(&req), StoreType::Disk);

        let req = TestRequest::default()
            .insert_header(("x-store-type", "network"))
            .to_http_request();
        assert_eq!(get_store_type(&req), StoreType::Network);

        let req = TestRequest::default()
            .to_http_request();
        assert_eq!(get_store_type(&req), StoreType::Network);
    }

    #[test]
    fn test_data_seed_from_string() {
        for personal in ["", "personal", "Personal"] {
            assert_eq!(DataSeed::try_from(personal.to_string()).unwrap(), DataSeed::Personal);
        }
        for resolver in ["resolver", "RESOLVER"] {
            assert_eq!(DataSeed::try_from(resolver.to_string()).unwrap(), DataSeed::Resolver);
        }
        for custom in ["My-Recipes", "my recipes"] {
            assert_eq!(DataSeed::try_from(custom.to_string()).unwrap(), DataSeed::Custom(custom.to_string()));
        }
        for spaced in [" ", "personal ", " resolver", "my-recipes\n"] {
            assert!(matches!(DataSeed::try_from(spaced.to_string()), Err(CreateError::InvalidData(_))), "[{}]", spaced);
        }
    }

    #[test]
    fn test_pnr_data_seed_is_public_by_default() {
        for (seed, expected) in [
            (None, DataSeed::Resolver),
            (Some(""), DataSeed::Resolver),
            (Some("resolver"), DataSeed::Resolver),
            (Some("personal"), DataSeed::Personal),
            (Some("my-recipes"), DataSeed::Custom("my-recipes".to_string())),
        ] {
            assert_eq!(DataSeed::for_pnr(seed.map(str::to_string)).unwrap(), expected, "{:?}", seed);
        }
        assert!(DataSeed::for_pnr(Some("personal ".to_string())).is_err());
    }

    #[test]
    fn test_data_seed_from_header() {
        use actix_web::http::header::HeaderValue;
        use actix_web::test::TestRequest;

        let seed_of = |value: &[u8]| data_seed(&TestRequest::default()
            .insert_header(("x-data-seed", HeaderValue::from_bytes(value).unwrap()))
            .to_http_request());
        assert_eq!(seed_of(b"").unwrap(), DataSeed::Personal);
        assert_eq!(seed_of(b"resolver").unwrap(), DataSeed::Resolver);
        assert_eq!(seed_of("Café".as_bytes()).unwrap(), DataSeed::Custom("Café".to_string()));
        assert!(matches!(seed_of(b"caf\xe9"), Err(CreateError::InvalidData(_))));

        assert_eq!(data_seed(&TestRequest::default().to_http_request()).unwrap(), DataSeed::Personal);
        assert_eq!(pnr_data_seed(&TestRequest::default().to_http_request()).unwrap(), DataSeed::Resolver);
    }
}
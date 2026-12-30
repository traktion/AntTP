use std::time::{Duration, SystemTime};
use actix_files::file_extension_to_mime;
use actix_http::header;
use actix_web::http::header::{CacheControl, CacheDirective, ContentLength, ContentRange, ContentRangeSpec, ContentType, ETag, EntityTag, Expires, HeaderName};
use ant_core::data::XorName;
use chrono::DateTime;
use hex::ToHex;
use mime::Mime;
use crate::service::identity_filter_service::IDENTITY_FILTER_HEADER;

#[derive(Clone)]
pub struct HeaderBuilder {
    cached_mutable_ttl: u32,
    is_signed: bool,
}

impl HeaderBuilder {
    
    /// The TTL is clamped to `u32::MAX` seconds (~136 years), the same ceiling used for
    /// immutable content. TTLs come from published records, so may be arbitrarily large, and
    /// an `Expires` date beyond year 9999 cannot be represented (httpdate panics).
    pub fn new(cached_mutable_ttl: u64) -> Self {
        Self { cached_mutable_ttl: u32::try_from(cached_mutable_ttl).unwrap_or(u32::MAX), is_signed: false }
    }

    /// Whether the content is signed. If so, browsers must ask whether they may still show it each time
    /// they use it, as the user could block the signer, or stop blocking them.
    pub fn with_signed(&self, is_signed: bool) -> Self {
        Self { is_signed, ..self.clone() }
    }
    
    pub fn build_cache_control_header(&self, is_resolved_from_mutable: bool) -> CacheControl {
        if self.is_signed {
            CacheControl(vec![CacheDirective::NoCache])
        } else if !is_resolved_from_mutable {
            CacheControl(vec![CacheDirective::MaxAge(u32::MAX), CacheDirective::Public]) // immutable
        } else {
            CacheControl(vec![CacheDirective::MaxAge(self.cached_mutable_ttl), CacheDirective::Public]) // mutable
        }
    }

    pub fn build_expires_header(&self, is_resolved_from_mutable: bool) -> Expires {
        if self.is_signed {
            Expires(SystemTime::now().into())
        } else if !is_resolved_from_mutable {
            Expires((SystemTime::now() + Duration::from_secs(u64::from(u32::MAX))).into()) // immutable
        } else {
            Expires((SystemTime::now() + Duration::from_secs(u64::from(self.cached_mutable_ttl))).into()) // mutable
        }
    }

    /// The identity filter of a request decides whether it gets the content. The signature of the data and
    /// its signer may be in the request too.
    pub fn build_vary_header(&self) -> (HeaderName, String) {
        (header::VARY, format!("{}, x-data-signature, x-signer-public-key", IDENTITY_FILTER_HEADER))
    }

    pub fn build_content_type_header(&self, extension: &str) -> ContentType {
        if extension != "" {
            ContentType(file_extension_to_mime(extension))
        } else {
            ContentType(mime::TEXT_HTML) // default to text/html
        }
    }

    pub fn build_last_modified_header(&self, time: u64) -> (HeaderName, String) {
        let mtime_datetime = DateTime::from_timestamp_millis( i64::try_from(time)
            .unwrap_or(0) * 1000)
            .unwrap_or(DateTime::default());
        let mtime_iso = mtime_datetime.format("%a, %d %b %Y %H:%M:%S GMT");
        (header::LAST_MODIFIED, mtime_iso.to_string())
    }

    pub fn build_content_type_header_from_mime(&self, mime: &Mime) -> ContentType {
        ContentType(mime.clone())
    }
    
    pub fn build_etag_header(&self, xor_name: &XorName) -> ETag {
        ETag(EntityTag::new_strong(xor_name.encode_hex()).to_owned())
    }

    pub fn build_server_header(&self) -> (HeaderName, String) {
        (header::SERVER, format!("{}/{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
    }
    
    pub fn build_content_range_header(&self, range_from: u64, range_to: u64, content_length: u64) -> ContentRange {
        ContentRange(ContentRangeSpec::Bytes { range: Some((range_from, range_to)), instance_length: Some(content_length) })
    }
    
    pub fn build_accept_ranges_header(&self) -> (HeaderName, &str) {
        (header::ACCEPT_RANGES, "bytes")
    }
    
    pub fn build_content_length_header(&self, content_length: u64) -> ContentLength {
        ContentLength(usize::try_from(content_length).unwrap_or(0))
    }
    
    pub fn build_location_header(&self, path: String) -> (HeaderName, String) {
        (header::LOCATION, path.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expires_header_with_max_ttl_does_not_panic() {
        let header_builder = HeaderBuilder::new(u64::MAX);
        let _ = header_builder.build_expires_header(true);
    }

    #[test]
    fn test_cache_control_header_clamps_large_ttl() {
        let header_builder = HeaderBuilder::new(u64::MAX);
        let cache_control = header_builder.build_cache_control_header(true);
        assert_eq!(cache_control, CacheControl(vec![CacheDirective::MaxAge(u32::MAX), CacheDirective::Public]));
    }

    #[test]
    fn test_signed_content_is_always_revalidated() {
        let header_builder = HeaderBuilder::new(60).with_signed(true);
        for is_mutable in [true, false] {
            assert_eq!(header_builder.build_cache_control_header(is_mutable), CacheControl(vec![CacheDirective::NoCache]));
        }
    }

    #[test]
    fn test_cache_control_header_uses_ttl() {
        let header_builder = HeaderBuilder::new(60);
        let cache_control = header_builder.build_cache_control_header(true);
        assert_eq!(cache_control, CacheControl(vec![CacheDirective::MaxAge(60), CacheDirective::Public]));
    }
}

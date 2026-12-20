use std::env;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use log::{info, warn};
use clap::Parser;
use crate::cors::parse_origin;
use crate::error::CreateError;
use saorsa_pqc::api::sig::{MlDsaPublicKey, MlDsaSecretKey};
use saorsa_pqc::ml_dsa_65;
use ant_core::data::XorName;

/// Default public passphrase for the shared PNR resolver key. Changing it moves the public namespace.
pub const DEFAULT_RESOLVER_SEED: &'static str = "anttp.resolver.v1";
/// BLAKE3 derive-key context for turning the resolver seed passphrase into the 32-byte ML-DSA-65 seed.
const RESOLVER_SEED_CONTEXT: &'static str = "anttp.resolver.seed.v1";
/// BLAKE3 derive-key context for turning the private app seed passphrase into the 32-byte ML-DSA-65 seed.
const APP_SEED_CONTEXT: &'static str = "anttp.app.seed.v1";
/// App seeds shorter than this are easy to guess, as owner public keys are visible on the network.
const MIN_APP_SEED_LENGTH: usize = 16;

#[derive(Clone, Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct AntTpConfig {
    #[arg(short, long, default_value = "0.0.0.0:18888")]
    pub listen_address: SocketAddr,

    #[arg(long, default_value = "0.0.0.0:18889")]
    pub https_listen_address: SocketAddr,

    #[arg(long, default_value = "0.0.0.0:18887")]
    pub grpc_listen_address: SocketAddr,

    #[arg(short, long, default_value = "")]
    pub static_file_directory: String,

    #[arg(short, long, default_value = "")]
    pub wallet_private_key: String,

    #[arg(short, long, default_value_t = 8)]
    pub download_threads: usize,

    /// Private passphrase used to derive your personal (app) key. Keep it secret and hard to guess
    #[arg(short, long, default_value = "")]
    pub app_private_seed: String,

    /// Address of the identity document that holds the app key (see POST /identity), which
    /// signed data can refer to. After a rotation, set it to the new document
    #[arg(long, default_value = "", value_parser = parse_identity_address)]
    pub app_identity: String,

    /// Public, well-known passphrase used to derive the shared PNR resolver key
    #[arg(short, long, default_value = DEFAULT_RESOLVER_SEED)]
    pub resolver_seed: String,

    #[arg(short, long, default_value = "43533a7c56b27cb44ef78d84458dd8494ead68ac71f53781ff166fa1a1b31a64")]
    pub bookmarks_address: String,

    #[arg(short, long, default_value_t = false)]
    pub uploads_disabled: bool,

    #[arg(long, default_value_t = false)]
    pub mcp_tools_disabled: bool,

    #[arg(long, default_value_t = false)]
    pub grpc_disabled: bool,

    #[arg(short, long, default_value_t = 5)]
    pub cached_mutable_ttl: u64,

    /// Connect to a devnet rather than the public network, using its manifest file. The manifest
    /// gives the peers, EVM network and wallet
    #[arg(long, default_value = "")]
    pub devnet_manifest: String,

    #[arg(short, long, default_value_t = AntTpConfig::get_default_map_cache_directory())]
    pub map_cache_directory: String,

    /// Directory where network writes are kept until they finish. Unlike the cache, it must not
    /// be cleared while writes are queued, as it also records what they have paid for
    #[arg(long, default_value_t = AntTpConfig::get_default_queue_directory())]
    pub queue_directory: String,

    /// Most space queued chunks may take in the queue directory, in MB. Writes are refused while
    /// there is no room for them
    #[arg(long, default_value_t = 4096)]
    pub queue_size: u64,

    /// EVM network to pay on: evm-arbitrum-one (the default) or evm-arbitrum-sepolia-test
    #[arg(short, long)]
    pub evm_network: Option<String>,

    #[arg(long, default_value_t = 1024)]
    pub immutable_disk_cache_size: usize,

    #[arg(long, default_value_t = 32)]
    pub immutable_memory_cache_size: usize,

    /// Size of ant-core's internal in-memory chunk cache, in chunks (up to 4 MB each).
    /// AntTP's hybrid cache already caches chunks, so this defaults to the minimum of 1.
    /// 0 means ant-core's default of 1024, not disabled.
    #[arg(long, default_value_t = 1)]
    pub ant_core_chunk_cache_size: usize,

    #[arg(short, long, default_value_t = 30)]
    pub idle_disconnect: u64,

    #[arg(long, default_value_t = 128)]
    pub command_buffer_size: usize,

    /// Number of lanes running network write commands. Writes to the same pointer or chunk
    /// always share a lane and keep their order; with more than one lane, one is kept for
    /// whole uploads. 1 runs every command one at a time.
    #[arg(long, default_value_t = 4)]
    pub command_threads: usize,

    /// Most chunk writes gathered into one batch, paid for in one transaction (at most 64).
    /// Includes the chunks of public data and archive uploads. Separate chunk writes are only
    /// gathered with more than one command thread; 1 pays for each chunk on its own.
    #[arg(long, default_value_t = 64)]
    pub chunk_batch_size: usize,

    #[arg(long, default_value = "")]
    pub access_list_address: String,

    /// Other origins whose pages may use the REST and MCP APIs from a browser, separated by
    /// commas (e.g. http://localhost:4200). Content can be read from any origin
    #[arg(long, value_delimiter = ',', value_parser = parse_origin)]
    pub cors_allowed_origins: Vec<String>,
}

impl AntTpConfig {

    pub fn read_args() -> AntTpConfig {
        let ant_tp_config = AntTpConfig::parse();
        info!("Listen address: [{}]", ant_tp_config.listen_address);
        info!("Static file directory: [{}]", ant_tp_config.static_file_directory);
        info!("Wallet private key: [*****]");
        info!("Download threads: [{}]", ant_tp_config.download_threads);
        info!("Uploads disabled: [{}]", ant_tp_config.uploads_disabled);
        info!("MCP tools disabled: [{}]", ant_tp_config.mcp_tools_disabled);
        info!("gRPC disabled: [{}]", ant_tp_config.grpc_disabled);
        if ant_tp_config.app_private_seed.is_empty() {
            info!("No app/personal private seed provided. Try this one: [{}]", hex::encode(rand::random::<[u8; 32]>()));
        } else {
            info!("App/personal private seed: [*****]");
            if ant_tp_config.app_private_seed.chars().count() < MIN_APP_SEED_LENGTH {
                warn!("App/personal private seed is shorter than {} characters and may be guessed", MIN_APP_SEED_LENGTH);
            }
        }
        if !ant_tp_config.app_identity.is_empty() {
            info!("App identity: [{}]", ant_tp_config.app_identity);
            if ant_tp_config.app_private_seed.is_empty() {
                warn!("An app identity is set without an app private seed, so it can't be used");
            }
        }
        info!("Bookmarks address: {:?}", ant_tp_config.bookmarks_address);
        info!("Cached mutable TTL: {:?}", ant_tp_config.cached_mutable_ttl);
        info!("Map cache directory: {:?}", ant_tp_config.map_cache_directory);
        info!("Queue directory: {:?}", ant_tp_config.queue_directory);
        info!("Queue size (MB): {:?}", ant_tp_config.queue_size);
        info!("Immutable disk cache size (MB): {:?}", ant_tp_config.immutable_disk_cache_size);
        info!("Immutable memory cache size (slots): {:?}", ant_tp_config.immutable_memory_cache_size);
        info!("ant-core chunk cache size (chunks): {:?}", ant_tp_config.ant_core_chunk_cache_size);
        info!("Idle disconnect from Autonomi (seconds): {:?}", ant_tp_config.idle_disconnect);
        info!("Command buffer size (slots): {:?}", ant_tp_config.command_buffer_size);
        info!("Command threads: [{}]", ant_tp_config.command_threads);
        info!("Chunk batch size: [{}]", ant_tp_config.chunk_batch_size);
        info!("Access list archive: {:?}", ant_tp_config.access_list_address);
        info!("Resolver seed: {:?}", ant_tp_config.resolver_seed);
        info!("CORS allowed origins: {:?}", ant_tp_config.cors_allowed_origins);
        ant_tp_config
    }

    /// Whether a request's `Host` header (`host[:port]`) addresses AntTP itself by IP address
    /// (e.g. `127.0.0.1:18888`), with an explicit port matching AntTP's HTTP or HTTPS listen
    /// port. Such a host has no name to resolve: its first label (e.g. `127`) is not a
    /// subdomain. Names, including `<name>.localhost:<port>`, are still resolved.
    pub fn is_own_host(&self, host: &str) -> bool {
        let Some((name, port)) = host.rsplit_once(':') else { return false };
        let Ok(port) = port.parse::<u16>() else { return false };
        let ip = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')).unwrap_or(name);
        ip.parse::<IpAddr>().is_ok()
            && (port == self.listen_address.port() || port == self.https_listen_address.port())
    }

    pub fn get_default_map_cache_directory() -> String {
        env::temp_dir().to_str().unwrap().to_owned() + "/anttp/cache/"
    }

    /// `anttp/queue` in the user's data directory (e.g. `~/.local/share`), or in the temporary
    /// directory if there is none.
    pub fn get_default_queue_directory() -> String {
        let from_home = |path: &str| env::home_dir().filter(|home| !home.as_os_str().is_empty()).map(|home| home.join(path));
        let from_env = |name: &str| env::var_os(name).filter(|path| !path.is_empty()).map(PathBuf::from);
        let data_directory = if cfg!(target_os = "macos") {
            from_home("Library/Application Support")
        } else if cfg!(target_os = "windows") {
            from_env("LOCALAPPDATA")
        } else {
            from_env("XDG_DATA_HOME").or_else(|| from_home(".local/share"))
        };
        data_directory.unwrap_or_else(env::temp_dir).join("anttp").join("queue").to_string_lossy().into_owned()
    }

    /// Derives the personal (app) key from the private app seed passphrase.
    pub fn get_app_private_key(&self) -> Result<MlDsaSecretKey, CreateError> {
        self.get_app_keypair().map(|(_, app_secret_key)| app_secret_key)
    }

    /// The public key of the personal (app) key, which others need to verify what it signs.
    pub fn get_app_public_key(&self) -> Result<MlDsaPublicKey, CreateError> {
        self.get_app_keypair().map(|(app_public_key, _)| app_public_key)
    }

    fn get_app_keypair(&self) -> Result<(MlDsaPublicKey, MlDsaSecretKey), CreateError> {
        if self.app_private_seed.is_empty() {
            return Err(CreateError::DataKeyMissing("app private seed is empty".to_string()));
        }
        Ok(ml_dsa_65().generate_keypair_from_seed(&Self::derive_app_seed(&self.app_private_seed)))
    }

    /// The 32-byte ML-DSA-65 seed (FIPS 204 xi) derived from an app seed passphrase.
    pub fn derive_app_seed(app_private_seed: &str) -> [u8; 32] {
        blake3::derive_key(APP_SEED_CONTEXT, app_private_seed.as_bytes())
    }

    /// Address of the identity document of the app key, if one is configured.
    pub fn get_app_identity(&self) -> Option<XorName> {
        crate::model::identity::parse_address(&self.app_identity).ok()
    }

    /// Derives the shared resolver key from the public resolver seed passphrase.
    pub fn get_resolver_private_key(&self) -> Result<MlDsaSecretKey, CreateError> {
        if self.resolver_seed.is_empty() {
            return Err(CreateError::DataKeyMissing("resolver seed is empty".to_string()));
        }
        Ok(Self::get_private_key_from_seed(&self.resolver_seed))
    }

    /// Derives the key of a seed passphrase given by a client. It is derived as the resolver key is,
    /// so a seed gives the same key whether it is sent by a client or set as the resolver seed.
    pub fn get_private_key_from_seed(seed: &str) -> MlDsaSecretKey {
        let (_, secret_key) = ml_dsa_65().generate_keypair_from_seed(&Self::derive_resolver_seed(seed));
        secret_key
    }

    /// The 32-byte ML-DSA-65 seed (FIPS 204 xi) derived from a resolver seed passphrase.
    /// Other software can use this seed directly, without BLAKE3.
    pub fn derive_resolver_seed(resolver_seed: &str) -> [u8; 32] {
        blake3::derive_key(RESOLVER_SEED_CONTEXT, resolver_seed.as_bytes())
    }
}

/// An identity document address is 64 hex characters, or empty for none.
fn parse_identity_address(address: &str) -> Result<String, String> {
    if address.is_empty() {
        return Ok(String::new());
    }
    crate::model::identity::parse_address(address).map(hex::encode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_identity_is_an_address() {
        let address = "ab".repeat(32);
        let config = AntTpConfig::try_parse_from(["anttp", "--app-identity", &address.to_uppercase()]).unwrap();
        assert_eq!(config.app_identity, address);
        assert_eq!(config.get_app_identity(), Some([0xab; 32]));
        assert_eq!(AntTpConfig::try_parse_from(["anttp"]).unwrap().get_app_identity(), None);
        for invalid in ["ab", "not hex", &"ab".repeat(1952)] {
            assert!(AntTpConfig::try_parse_from(["anttp", "--app-identity", invalid]).is_err(), "{}", invalid);
        }
    }

    #[test]
    fn test_resolver_seed_default_derives_stable_key() {
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        assert_eq!(config.resolver_seed, DEFAULT_RESOLVER_SEED);
        let key_a = config.get_resolver_private_key().unwrap();
        let key_b = AntTpConfig::try_parse_from(&["anttp"]).unwrap().get_resolver_private_key().unwrap();
        assert_eq!(key_a.to_bytes(), key_b.to_bytes());
        // seed published for other software must reproduce the same key
        let (_, from_seed) = ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_resolver_seed(DEFAULT_RESOLVER_SEED));
        assert_eq!(key_a.to_bytes(), from_seed.to_bytes());
    }

    #[test]
    fn test_resolver_seed_custom_and_empty() {
        let default_key = AntTpConfig::try_parse_from(&["anttp"]).unwrap().get_resolver_private_key().unwrap();
        let custom = AntTpConfig::try_parse_from(&["anttp", "--resolver-seed", "my.private.resolver"]).unwrap();
        assert_ne!(custom.get_resolver_private_key().unwrap().to_bytes(), default_key.to_bytes());
        let empty = AntTpConfig::try_parse_from(&["anttp", "--resolver-seed", ""]).unwrap();
        assert!(empty.get_resolver_private_key().is_err());
    }

    #[test]
    fn test_client_seed_derives_same_key_as_resolver_seed() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--resolver-seed", "My-Recipes"]).unwrap();
        let resolver_key = config.get_resolver_private_key().unwrap().to_bytes();
        assert_eq!(AntTpConfig::get_private_key_from_seed("My-Recipes").to_bytes(), resolver_key);
        assert_ne!(AntTpConfig::get_private_key_from_seed("my-recipes").to_bytes(), resolver_key);
    }

    #[test]
    fn test_app_private_seed_derives_stable_distinct_key() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--app-private-seed", "my long private app seed"]).unwrap();
        let key_a = config.get_app_private_key().unwrap();
        let key_b = config.get_app_private_key().unwrap();
        assert_eq!(key_a.to_bytes(), key_b.to_bytes());
        let (_, from_seed) = ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_app_seed("my long private app seed"));
        assert_eq!(key_a.to_bytes(), from_seed.to_bytes());
        // same passphrase as a resolver seed must not give the same key (separate contexts)
        let as_resolver = AntTpConfig::try_parse_from(&["anttp", "--resolver-seed", "my long private app seed"]).unwrap();
        assert_ne!(as_resolver.get_resolver_private_key().unwrap().to_bytes(), key_a.to_bytes());
        let other = AntTpConfig::try_parse_from(&["anttp", "--app-private-seed", "another private app seed"]).unwrap();
        assert_ne!(other.get_app_private_key().unwrap().to_bytes(), key_a.to_bytes());
    }

    #[test]
    fn test_app_private_seed_empty_is_missing() {
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        assert!(config.app_private_seed.is_empty());
        assert!(config.get_app_private_key().is_err());
        assert!(config.get_app_public_key().is_err());
    }

    #[test]
    fn test_anttp_config_mcp_tools_disabled_default() {
        // We can't easily test Parser::parse() without changing args, 
        // but we can test the structure's default behavior if we had a way to construct it.
        // Since we are using clap Parser, let's test with try_parse_from
        
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        assert!(!config.mcp_tools_disabled);
    }

    #[test]
    fn test_anttp_config_mcp_tools_disabled_long_arg() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--mcp-tools-disabled"]).unwrap();
        assert!(config.mcp_tools_disabled);
    }

    #[test]
    fn test_anttp_config_grpc_disabled_default() {
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        assert!(!config.grpc_disabled);
    }

    #[test]
    fn test_anttp_config_grpc_disabled_long_arg() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--grpc-disabled"]).unwrap();
        assert!(config.grpc_disabled);
    }

    #[test]
    fn test_is_own_host_matches_listen_ports() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--listen-address", "0.0.0.0:28888", "--https-listen-address", "0.0.0.0:28889"]).unwrap();
        assert!(config.is_own_host("127.0.0.1:28888"));
        assert!(config.is_own_host("192.168.1.10:28889"));
        assert!(config.is_own_host("[::1]:28888"));
    }

    #[test]
    fn test_is_own_host_ignores_names_and_other_ports() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--listen-address", "0.0.0.0:28888", "--https-listen-address", "0.0.0.0:28889"]).unwrap();
        assert!(!config.is_own_host("127.0.0.1"));
        assert!(!config.is_own_host("127.0.0.1:8080"));
        assert!(!config.is_own_host("localhost"));
        assert!(!config.is_own_host("localhost:28888"));
        assert!(!config.is_own_host("my-site.localhost:28888"));
        assert!(!config.is_own_host("my-site"));
        assert!(!config.is_own_host("my-site:8080"));
        assert!(!config.is_own_host("[::1]"));
        assert!(!config.is_own_host("::1"));
        assert!(!config.is_own_host(""));
    }
}

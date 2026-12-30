use std::path::Path;
use ant_core::config::{resolve_bootstrap_multiaddrs, resolve_evm_network};
use ant_core::data::{DevnetManifest, MultiAddr};
use evmlib::Network;
use crate::config::anttp_config::AntTpConfig;

/// The network AntTP connects to, and the EVM network that payments are made on.
#[derive(Clone, Debug)]
pub struct TargetNetwork {
    pub evm_network: Network,
    /// Set when connecting to a devnet, which is then the only network ever used.
    pub devnet: Option<Devnet>,
}

#[derive(Clone, Debug)]
pub struct Devnet {
    pub bootstrap_peers: Vec<MultiAddr>,
    /// Whether the peers are on this machine's loopback address, which clients refuse by default.
    pub allow_loopback: bool,
}

impl From<Network> for TargetNetwork {
    fn from(evm_network: Network) -> Self {
        Self { evm_network, devnet: None }
    }
}

impl TargetNetwork {
    /// The network chosen by the options. For a devnet, the config is changed to use its wallet,
    /// and a queue and cache of its own, so that writes meant for another network are never
    /// resumed on it.
    pub fn select(config: &mut AntTpConfig) -> Result<Self, String> {
        if config.devnet_manifest.is_empty() {
            return Ok(public_network(config.evm_network.as_deref())?.into());
        }
        if let Some(name) = config.evm_network.as_deref() && !name.eq_ignore_ascii_case("local") {
            return Err(format!("--evm-network [{}] cannot be used with --devnet-manifest, which gives the EVM network", name));
        }

        let path = config.devnet_manifest.clone();
        let invalid = |e: String| format!("cannot use devnet manifest [{}]: {}", path, e);
        let json = std::fs::read(&path).map_err(|e| invalid(e.to_string()))?;
        let manifest: DevnetManifest = serde_json::from_slice(&json).map_err(|e| invalid(e.to_string()))?;
        let evm_network = resolve_evm_network(Some("local"), Some(&manifest)).map_err(|e| invalid(e.to_string()))?;
        let bootstrap_peers = resolve_bootstrap_multiaddrs(&[], Some(&manifest)).map_err(|e| invalid(e.to_string()))?;
        if bootstrap_peers.is_empty() {
            return Err(invalid("it has no bootstrap peers".to_string()));
        }

        // a devnet on a public testnet has no wallet of its own
        let devnet_key = manifest.evm.map(|evm| evm.wallet_private_key).unwrap_or_default();
        if !devnet_key.is_empty() {
            if !config.wallet_private_key.is_empty() {
                return Err("--wallet-private-key cannot be used with this devnet, which has a funded wallet of its own".to_string());
            }
            config.wallet_private_key = devnet_key;
        }
        let id = blake3::hash(&json).to_hex()[..8].to_string();
        config.queue_directory = devnet_directory(&config.queue_directory, &id);
        config.map_cache_directory = devnet_directory(&config.map_cache_directory, &id);
        // its identities aren't on any other network
        config.contacts_file = devnet_directory(&config.contacts_file, &id);

        let allow_loopback = bootstrap_peers.iter()
            .filter_map(MultiAddr::socket_addr)
            .any(|address| address.ip().is_loopback());
        Ok(Self { evm_network, devnet: Some(Devnet { bootstrap_peers, allow_loopback }) })
    }

    /// Tells this network apart from others that are paid for on the same EVM network, by its bootstrap
    /// peers. It changes if the list of peers does, even if they are on the same network.
    pub fn id(&self) -> String {
        match &self.devnet {
            Some(devnet) => network_id(&self.evm_network, devnet.bootstrap_peers.iter().map(ToString::to_string)),
            None => {
                // if they can't be loaded, there is no network to connect to
                let peers = ant_core::config::load_bootstrap_peers().ok().flatten().unwrap_or_default();
                network_id(&self.evm_network, peers.iter().map(ToString::to_string))
            }
        }
    }
}

/// An ID for the network with these peers. They can be listed in any order.
fn network_id(evm_network: &Network, peers: impl Iterator<Item = String>) -> String {
    let mut peers: Vec<String> = peers.collect();
    peers.sort();
    let hash = blake3::hash(peers.join("\n").as_bytes()).to_hex();
    format!("{}-{}", evm_network.identifier(), &hash[..16])
}

/// Arbitrum One is only used if no network is named, so a typo cannot spend real tokens.
fn public_network(name: Option<&str>) -> Result<Network, String> {
    let Some(name) = name else { return Ok(Network::ArbitrumOne) };
    match name.to_lowercase().as_str() {
        "evm-arbitrum-one" | "arbitrum-one" | "arbitrumone" => Ok(Network::ArbitrumOne),
        "evm-arbitrum-sepolia-test" | "arbitrum-sepolia" | "arbitrumsepoliatest" => Ok(Network::ArbitrumSepoliaTest),
        "local" => Err("--evm-network [local] needs a --devnet-manifest".to_string()),
        _ => Err(format!("unknown --evm-network [{}]: use evm-arbitrum-one or evm-arbitrum-sepolia-test, or --devnet-manifest for a devnet", name)),
    }
}

/// A directory (or file) next to `directory`, for the devnet with this ID only.
fn devnet_directory(directory: &str, id: &str) -> String {
    let path = Path::new(directory);
    let name = path.file_name().map(|name| format!("{}-", name.to_string_lossy())).unwrap_or_default();
    let own_name = format!("{}devnet-{}", name, id);
    let own_path = if name.is_empty() { path.join(own_name) } else { path.with_file_name(own_name) };
    own_path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::{json, Value};

    const KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    fn manifest(peer: &str) -> Value {
        json!({
            "base_port": 20000, "node_count": 25, "data_dir": "/tmp/devnet", "created_at": "2026-12-18T00:00:00Z",
            "bootstrap": [peer],
            "evm": {
                "rpc_url": "http://172.17.0.2:8545/", "wallet_private_key": KEY,
                "payment_token_address": "0x5FbDB2315678afecb367f032d93F642f64180aa3",
                "payment_vault_address": "0x8464135c8F25Da09e49BC8782676a84730C318bC",
            },
        })
    }

    fn select(args: &[&str]) -> (AntTpConfig, Result<TargetNetwork, String>) {
        let mut config = AntTpConfig::try_parse_from([&["anttp"], args].concat()).unwrap();
        let target = TargetNetwork::select(&mut config);
        (config, target)
    }

    fn select_devnet(manifest: &Value, args: &[&str]) -> (AntTpConfig, Result<TargetNetwork, String>) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("manifest.json");
        std::fs::write(&path, manifest.to_string()).unwrap();
        select(&[&["--devnet-manifest", path.to_str().unwrap()], args].concat())
    }

    #[test]
    fn test_network_id_depends_on_the_peers_and_the_evm_network() {
        let id = |evm_network: Network, peers: &[&str]| network_id(&evm_network, peers.iter().map(ToString::to_string));
        let first = id(Network::ArbitrumSepoliaTest, &["1.1.1.1:1", "2.2.2.2:2"]);
        assert_eq!(first, id(Network::ArbitrumSepoliaTest, &["2.2.2.2:2", "1.1.1.1:1"]));
        assert_ne!(first, id(Network::ArbitrumSepoliaTest, &["3.3.3.3:3"]));
        assert_ne!(first, id(Network::ArbitrumOne, &["1.1.1.1:1", "2.2.2.2:2"]));
    }

    #[test]
    fn test_arbitrum_one_only_by_default_or_by_name() {
        for args in [vec![], vec!["--evm-network", "evm-arbitrum-one"], vec!["--evm-network", "ArbitrumOne"]] {
            let target = select(&args).1.unwrap();
            assert_eq!(target.evm_network, Network::ArbitrumOne);
            assert!(target.devnet.is_none());
        }
        assert_eq!(select(&["--evm-network", "arbitrumsepoliatest"]).1.unwrap().evm_network, Network::ArbitrumSepoliaTest);
        for name in ["", "local", "arbitrum-sepolla"] {
            assert!(select(&["--evm-network", name]).1.is_err(), "[{}] was accepted", name);
        }
    }

    #[test]
    fn test_devnet_gives_peers_wallet_and_evm_network() {
        let (config, target) = select_devnet(&manifest("/ip4/172.17.0.2/udp/20000/quic"), &[]);
        let target = target.unwrap();
        assert!(matches!(&target.evm_network, Network::Custom(custom) if custom.rpc_url_http.as_str() == "http://172.17.0.2:8545/"));
        let devnet = target.devnet.unwrap();
        assert_eq!(devnet.bootstrap_peers[0].socket_addr(), Some("172.17.0.2:20000".parse().unwrap()));
        assert!(!devnet.allow_loopback);
        assert_eq!(config.wallet_private_key, KEY);

        let target = select_devnet(&manifest("/ip4/127.0.0.1/udp/20000/quic"), &["--evm-network", "local"]).1.unwrap();
        assert!(target.devnet.unwrap().allow_loopback);
    }

    #[test]
    fn test_devnet_has_its_own_directories() {
        let args = ["--queue-directory", "/data/queue", "--map-cache-directory", "/data/cache/", "--contacts-file", "/data/contacts.json"];
        let first = select_devnet(&manifest("/ip4/172.17.0.2/udp/20000/quic"), &args).0;
        assert!(first.queue_directory.starts_with("/data/queue-devnet-"), "{}", first.queue_directory);
        assert!(first.map_cache_directory.starts_with("/data/cache-devnet-"), "{}", first.map_cache_directory);
        assert!(first.contacts_file.starts_with("/data/contacts.json-devnet-"), "{}", first.contacts_file);
        let second = select_devnet(&manifest("/ip4/172.17.0.2/udp/20001/quic"), &args).0;
        assert_ne!(first.queue_directory, second.queue_directory);
        // another network's directories are left as they are
        assert_eq!(select(&args).0.queue_directory, "/data/queue");
    }

    #[test]
    fn test_devnet_refuses_other_networks_and_wallets() {
        let valid = manifest("/ip4/172.17.0.2/udp/20000/quic");
        assert!(select_devnet(&valid, &["--evm-network", "evm-arbitrum-one"]).1.is_err());
        assert!(select_devnet(&valid, &["--wallet-private-key", KEY]).1.is_err());
        // a devnet without a wallet, e.g. on Arbitrum Sepolia, can be given one
        let mut without_wallet = valid.clone();
        without_wallet["evm"]["wallet_private_key"] = json!("");
        assert!(select_devnet(&without_wallet, &["--wallet-private-key", KEY]).1.is_ok());
    }

    #[test]
    fn test_unusable_manifests_are_errors() {
        assert!(select(&["--devnet-manifest", "/no/such/manifest.json"]).1.is_err());
        assert!(select_devnet(&json!({}), &[]).1.is_err());
        let valid = manifest("/ip4/172.17.0.2/udp/20000/quic");
        let mut without_evm = valid.clone();
        without_evm.as_object_mut().unwrap().remove("evm");
        assert!(select_devnet(&without_evm, &[]).1.is_err());
        let mut without_peers = valid;
        without_peers["bootstrap"] = json!([]);
        assert!(select_devnet(&without_peers, &[]).1.is_err());
    }
}

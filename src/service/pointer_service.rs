#[double]
use crate::client::PointerCachingClient;
use crate::config::anttp_config::AntTpConfig;
use crate::controller::{DataSeed, StoreType};
use crate::error::pointer_error::PointerError;
use crate::error::{CreateError, GetError, UpdateError};
use crate::model::pnr_name::parse_name;
use crate::service::{get_secret_key, pointer_key_from_name};
#[double]
use crate::service::resolver_service::ResolverService;
use ant_core::data::{pointer_address, MlDsaPublicKey, MlDsaSecretKey, PointerTarget, PointerTargetKind, XorName};
use hex::FromHex;
use log::{info, warn};
use mockall_double::double;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Pointer {
    pub name: Option<String>,
    pub content: String,
    #[schema(read_only)]
    pub address: Option<String>,
    /// Counter of the pointer state. Ignored on create/update, as the client signs the next counter.
    #[schema(read_only)]
    pub counter: Option<u64>,
    #[schema(read_only)]
    pub cost: Option<String>,
    /// Target type of the pointer content: chunk (default) or pointer
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    /// Final state: the pointer can never change again. When set on create/update, a pointer
    /// target hands the address over to that pointer (transfer) and a chunk target freezes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /command`.
    /// Empty when nothing is sent to the network, and not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

impl Pointer {
    pub fn new(name: Option<String>, content: String, address: Option<String>, counter: Option<u64>, cost: Option<String>, target_kind: Option<String>) -> Self {
        Pointer { name, content, address, counter, cost, target_kind, is_final: None, command_ids: None }
    }

    /// Adds the IDs of the commands queued to write it.
    pub fn with_command_ids(mut self, command_ids: &[u128]) -> Self {
        self.command_ids = Some(crate::service::command_ids(command_ids));
        self
    }

    pub fn with_final(mut self, is_final: bool) -> Self {
        self.is_final = Some(is_final);
        self
    }

    fn is_final_request(&self) -> bool {
        self.is_final.unwrap_or(false)
    }

    fn from_record(name: Option<String>, record: &ant_core::data::Pointer) -> Self {
        let target = record.target();
        Pointer::new(
            name,
            hex::encode(target.address),
            Some(hex::encode(record.address())),
            Some(record.counter()),
            None,
            Some(target_kind_name(&target)),
        ).with_final(record.is_terminal())
    }
}

fn target_kind_name(target: &PointerTarget) -> String {
    match target.kind() {
        Some(PointerTargetKind::Chunk) => "chunk".to_string(),
        Some(PointerTargetKind::Pointer) => "pointer".to_string(),
        None => format!("unknown({})", target.kind_tag()),
    }
}

#[derive(Clone)]
pub struct PointerService {
    pointer_caching_client: PointerCachingClient,
    ant_tp_config: AntTpConfig,
    resolver_service: ResolverService,
}

impl PointerService {

    pub fn new(pointer_caching_client: PointerCachingClient, ant_tp_config: AntTpConfig, resolver_service: ResolverService) -> Self {
        PointerService { pointer_caching_client, ant_tp_config, resolver_service }
    }

    pub async fn create_pointer(&self, pointer: Pointer, store_type: StoreType, data_seed: DataSeed) -> Result<Pointer, PointerError> {
        let is_final = pointer.is_final_request();
        let name = match pointer.name {
            Some(name) => name,
            None => return Err(CreateError::InvalidData("Name must be provided".to_string()).into())
        };
        let name = parse_name(&name).map_err(|e| CreateError::InvalidData(e.to_string()))?;
        let (owner, secret_key) = self.pointer_key(&name, data_seed)?;
        let target = parse_target(&pointer.content, &pointer.target_kind)?;

        info!("Create pointer from name [{}] for target [{}], final [{}]", name, &pointer.content, is_final);
        let record = if is_final {
            self.pointer_caching_client.pointer_finalize(&secret_key, &owner, target, store_type).await?
        } else {
            self.pointer_caching_client.pointer_create(&secret_key, &owner, target, store_type).await?
        };
        info!("Queued command to create pointer at [{}]", hex::encode(record.value.address()));
        Ok(Pointer::from_record(Some(name), &record.value).with_command_ids(&record.command_ids))
    }

    pub async fn update_pointer(&self, address: String, pointer: Pointer, store_type: StoreType, data_seed: DataSeed) -> Result<Pointer, PointerError> {
        let is_final = pointer.is_final_request();
        let name = match pointer.name {
            Some(name) => name,
            None => return Err(UpdateError::InvalidData("Name must be provided".to_string()).into())
        };
        let name = parse_name(&name).map_err(|e| UpdateError::InvalidData(e.to_string()))?;
        let resolved_address = self.resolve_address(address, data_seed.clone()).await?;
        let (owner, secret_key) = self.pointer_key(&name, data_seed)?;
        if resolved_address != pointer_address(&owner) {
            warn!("Address [{}] is not derived from name [{}].", hex::encode(resolved_address), name);
            return Err(UpdateError::NotDerivedAddress(
                format!("Address [{}] is not derived from name [{}].", hex::encode(resolved_address), name)).into());
        }
        let target = parse_target(&pointer.content, &pointer.target_kind)?;

        info!("Update pointer with name [{}] for target [{}], final [{}]", name, &pointer.content, is_final);
        let record = if is_final {
            self.pointer_caching_client.pointer_update_final(&secret_key, &owner, target, store_type).await?
        } else {
            self.pointer_caching_client.pointer_update(&secret_key, &owner, target, store_type).await?
        };
        info!("Queued command to update pointer at [{}]", hex::encode(record.value.address()));
        Ok(Pointer::from_record(Some(name), &record.value).with_command_ids(&record.command_ids))
    }

    pub async fn get_pointer(&self, address: String, data_seed: DataSeed) -> Result<Pointer, PointerError> {
        let pointer_address = self.resolve_address(address, data_seed).await?;
        self.get_pointer_at(&pointer_address).await
    }

    /// Gets the pointer at an address. A pointer the network doesn't have is `RecordNotFound`, and
    /// a failure to look it up is another error.
    pub async fn get_pointer_at(&self, pointer_address: &XorName) -> Result<Pointer, PointerError> {
        info!("Get pointer with resolved_address [{}]", hex::encode(pointer_address));
        let record = self.pointer_caching_client.pointer_get(pointer_address).await?;
        let pointer = Pointer::from_record(None, &record);
        info!("Retrieved pointer at address [{}] value [{}] kind [{:?}]", hex::encode(pointer_address), pointer.content, pointer.target_kind);
        Ok(pointer)
    }

    /// Gets the pointer at an address, refreshing it from the network first if its cache entry has
    /// expired, so the answer is never older than the cache TTL.
    pub async fn get_fresh_pointer_at(&self, pointer_address: &XorName) -> Result<Pointer, PointerError> {
        let record = self.pointer_caching_client.pointer_get_fresh(pointer_address).await?;
        Ok(Pointer::from_record(None, &record))
    }

    /// Gets a pointer from the cache only, without looking it up on the network.
    pub async fn get_cached_pointer(&self, address: String, data_seed: DataSeed) -> Result<Option<Pointer>, PointerError> {
        let pointer_address = self.resolve_address(address, data_seed).await?;
        self.get_cached_pointer_at(&pointer_address).await
    }

    /// Gets the pointer at an address from the cache only, without looking it up on the network.
    pub async fn get_cached_pointer_at(&self, pointer_address: &XorName) -> Result<Option<Pointer>, PointerError> {
        Ok(self.pointer_caching_client.pointer_get_cached(pointer_address).await?
            .map(|record| Pointer::from_record(None, &record)))
    }

    /// Creates a final pointer to a chunk, owned by `owner` itself rather than by a key derived from
    /// a name, so that it is at `pointer_address(owner)`. Identity documents are linked this way.
    pub async fn finalize_pointer_with_key(&self, secret_key: &MlDsaSecretKey, owner: &MlDsaPublicKey, target: XorName, store_type: StoreType) -> Result<Pointer, PointerError> {
        info!("Create final pointer at [{}] for target [{}]", hex::encode(pointer_address(owner)), hex::encode(target));
        let record = self.pointer_caching_client
            .pointer_finalize(secret_key, owner, PointerTarget::new(PointerTargetKind::Chunk, target), store_type).await?;
        Ok(Pointer::from_record(None, &record.value).with_command_ids(&record.command_ids))
    }

    /// Address of the pointer named `name` that is owned by the key of the data seed.
    pub fn get_named_address(&self, name: &str, data_seed: DataSeed) -> Result<String, CreateError> {
        let name = parse_name(name).map_err(|e| CreateError::InvalidData(e.to_string()))?;
        let (owner, _) = self.pointer_key(&name, data_seed)?;
        Ok(hex::encode(pointer_address(&owner)))
    }

    /// Hex addresses are used as-is, otherwise the address is treated as a pointer name
    /// owned by the key of the data seed. Resolver names (bookmarks/PNR) are not used here, as they
    /// resolve to the final content target, not to a pointer.
    async fn resolve_address(&self, address: String, data_seed: DataSeed) -> Result<XorName, PointerError> {
        if self.resolver_service.is_immutable_address(&address) {
            Ok(XorName::from_hex(address.as_str())?)
        } else {
            let name = parse_name(&address).map_err(|e| GetError::BadAddress(e.to_string()))?;
            let (owner, _) = self.pointer_key(&name, data_seed)
                .map_err(|e| GetError::DerivationKeyMissing(e.to_string()))?;
            Ok(pointer_address(&owner))
        }
    }

    /// The name must have been parsed, so that it gives the same key however it was written.
    fn pointer_key(&self, name: &str, data_seed: DataSeed) -> Result<(MlDsaPublicKey, MlDsaSecretKey), CreateError> {
        let secret_key = get_secret_key(&self.ant_tp_config, data_seed)?;
        Ok(pointer_key_from_name(&secret_key, name))
    }
}

fn parse_target(content: &String, target_kind: &Option<String>) -> Result<PointerTarget, CreateError> {
    let address = XorName::from_hex(content.as_str())
        .map_err(|e| CreateError::InvalidData(format!("Invalid pointer target [{}]: {}", content, e)))?;
    let kind = match target_kind.as_deref().map(str::to_lowercase).as_deref() {
        None | Some("") | Some("chunk") => PointerTargetKind::Chunk,
        Some("pointer") => PointerTargetKind::Pointer,
        Some(other) => return Err(CreateError::InvalidData(format!("Invalid pointer target kind [{}]: expected chunk or pointer", other))),
    };
    Ok(PointerTarget::new(kind, address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::pointer_caching_client::MockPointerCachingClient;
    use crate::client::Written;
    use crate::service::resolver_service::MockResolverService;
    use ant_core::data::ml_dsa_65;
    use clap::Parser;
    use mockall::predicate::*;

    const TARGET_HEX: &str = "b40e045a6fbed33b27039aa8383c9dbf286e19a7265141c2da3085e0c8571527";

    fn test_config() -> AntTpConfig {
        AntTpConfig::try_parse_from(&["anttp"]).unwrap()
    }

    fn custom_data_seed() -> (DataSeed, MlDsaSecretKey) {
        let seed = "my-recipes";
        (DataSeed::Custom(seed.to_string()), AntTpConfig::get_private_key_from_seed(seed))
    }

    fn create_test_pointer(kind: PointerTargetKind, counter_updates: u64) -> ant_core::data::Pointer {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[7u8; 32]);
        create_record(&owner, &secret_key, kind, counter_updates)
    }

    fn create_record(owner: &MlDsaPublicKey, secret_key: &MlDsaSecretKey, kind: PointerTargetKind, counter_updates: u64) -> ant_core::data::Pointer {
        let target = PointerTarget::new(kind, XorName::from_hex(TARGET_HEX).unwrap());
        let mut pointer = ant_core::data::Pointer::create(secret_key, owner, target).unwrap();
        for _ in 0..counter_updates {
            pointer = pointer.update(secret_key, target).unwrap();
        }
        pointer
    }

    fn pointer_request(name: Option<&str>, target_kind: Option<&str>) -> Pointer {
        Pointer::new(name.map(str::to_string), TARGET_HEX.to_string(), None, None, None, target_kind.map(str::to_string))
    }

    #[test]
    fn test_pointer_key_from_name_is_deterministic_and_name_scoped() {
        let (_, secret_key) = custom_data_seed();
        let (owner_a, _) = pointer_key_from_name(&secret_key, "a");
        let (owner_a2, _) = pointer_key_from_name(&secret_key, "a");
        let (owner_b, _) = pointer_key_from_name(&secret_key, "b");
        assert_eq!(pointer_address(&owner_a), pointer_address(&owner_a2));
        assert_ne!(pointer_address(&owner_a), pointer_address(&owner_b));
    }

    #[test]
    fn test_parse_target() {
        assert_eq!(parse_target(&TARGET_HEX.to_string(), &None).unwrap().kind(), Some(PointerTargetKind::Chunk));
        assert_eq!(parse_target(&TARGET_HEX.to_string(), &Some("Pointer".to_string())).unwrap().kind(), Some(PointerTargetKind::Pointer));
        assert!(parse_target(&TARGET_HEX.to_string(), &Some("graph".to_string())).is_err());
        assert!(parse_target(&"not-hex".to_string(), &None).is_err());
    }

    #[tokio::test]
    async fn test_create_pointer_success() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "test-pointer");
        let expected_address = pointer_address(&owner);
        let record = create_record(&owner, &pointer_sk, PointerTargetKind::Chunk, 0);

        mock_pointer_caching_client
            .expect_pointer_create()
            .withf(move |_, o, t, s| pointer_address(o) == expected_address
                && t.kind() == Some(PointerTargetKind::Chunk) && *s == StoreType::Network)
            .times(1)
            .returning(move |_, _, _, _| Ok(Written::new(record.clone(), Some(3))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), MockResolverService::default());
        let created = service.create_pointer(pointer_request(Some("test-pointer"), None), StoreType::Network, data_seed).await.unwrap();

        assert_eq!(created.name, Some("test-pointer".to_string()));
        assert_eq!(created.content, TARGET_HEX);
        assert_eq!(created.address, Some(hex::encode(expected_address)));
        assert_eq!(created.counter, Some(0));
        assert_eq!(created.target_kind, Some("chunk".to_string()));
        assert_eq!(created.command_ids, Some(vec!["3".to_string()]));
    }

    #[tokio::test]
    async fn test_create_pointer_no_name_error() {
        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), MockResolverService::default());
        let result = service.create_pointer(pointer_request(None, None), StoreType::Network, DataSeed::Personal).await;
        assert!(matches!(result, Err(PointerError::CreateError(CreateError::InvalidData(_)))));
    }

    #[tokio::test]
    async fn test_create_pointer_missing_key_error() {
        // default config has no (valid) app private key
        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), MockResolverService::default());
        let result = service.create_pointer(pointer_request(Some("test-pointer"), None), StoreType::Network, DataSeed::Personal).await;
        assert!(matches!(result, Err(PointerError::CreateError(CreateError::DataKeyMissing(_)))));
    }

    #[tokio::test]
    async fn test_create_pointer_invalid_target_kind_error() {
        let (data_seed, _) = custom_data_seed();
        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), MockResolverService::default());
        let result = service.create_pointer(pointer_request(Some("test-pointer"), Some("scratchpad")), StoreType::Network, data_seed).await;
        assert!(matches!(result, Err(PointerError::CreateError(CreateError::InvalidData(_)))));
    }

    #[tokio::test]
    async fn test_update_pointer_by_address_success() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "test-pointer");
        let address_hex = hex::encode(pointer_address(&owner));
        let record = create_record(&owner, &pointer_sk, PointerTargetKind::Pointer, 1);

        mock_resolver_service.expect_is_immutable_address().returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_update()
            .withf(|_, _, t, s| t.kind() == Some(PointerTargetKind::Pointer) && *s == StoreType::Memory)
            .times(1)
            .returning(move |_, _, _, _| Ok(Written::new(record.clone(), Some(3))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let updated = service.update_pointer(address_hex.clone(), pointer_request(Some("test-pointer"), Some("pointer")), StoreType::Memory, data_seed).await.unwrap();

        assert_eq!(updated.address, Some(address_hex));
        assert_eq!(updated.counter, Some(1));
        assert_eq!(updated.target_kind, Some("pointer".to_string()));
    }

    #[tokio::test]
    async fn test_update_pointer_by_name_success() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "test-pointer");
        let record = create_record(&owner, &pointer_sk, PointerTargetKind::Chunk, 1);

        mock_resolver_service.expect_is_immutable_address().returning(|_| false);
        mock_pointer_caching_client
            .expect_pointer_update()
            .times(1)
            .returning(move |_, _, _, _| Ok(Written::new(record.clone(), Some(3))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let updated = service.update_pointer("test-pointer".to_string(), pointer_request(Some("test-pointer"), None), StoreType::Network, data_seed).await.unwrap();

        assert_eq!(updated.address, Some(hex::encode(pointer_address(&owner))));
        assert_eq!(updated.command_ids, Some(vec!["3".to_string()]));
    }

    #[tokio::test]
    async fn test_update_pointer_address_mismatch_error() {
        let mut mock_resolver_service = MockResolverService::default();
        let (data_seed, _) = custom_data_seed();

        mock_resolver_service.expect_is_immutable_address().returning(|_| true);

        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), mock_resolver_service);
        let result = service.update_pointer(TARGET_HEX.to_string(), pointer_request(Some("test-pointer"), None), StoreType::Network, data_seed).await;

        assert!(matches!(result, Err(PointerError::UpdateError(UpdateError::NotDerivedAddress(_)))));
    }

    #[tokio::test]
    async fn test_update_pointer_not_found_error() {
        for is_final in [false, true] {
            let mut mock_pointer_caching_client = MockPointerCachingClient::default();
            let mut mock_resolver_service = MockResolverService::default();
            let (data_seed, _) = custom_data_seed();
            let not_found = |_: &MlDsaSecretKey, _: &MlDsaPublicKey, _, _| Err(GetError::RecordNotFound("none".to_string()).into());

            mock_resolver_service.expect_is_immutable_address().returning(|_| false);
            mock_pointer_caching_client.expect_pointer_update().times(usize::from(!is_final)).returning(not_found);
            mock_pointer_caching_client.expect_pointer_update_final().times(usize::from(is_final)).returning(not_found);

            let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
            let request = pointer_request(Some("test-pointer"), None).with_final(is_final);
            let result = service.update_pointer("test-pointer".to_string(), request, StoreType::Network, data_seed).await;
            assert!(matches!(result, Err(PointerError::GetError(GetError::RecordNotFound(_)))));
        }
    }

    #[tokio::test]
    async fn test_update_pointer_no_name_error() {
        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), MockResolverService::default());
        let result = service.update_pointer(TARGET_HEX.to_string(), pointer_request(None, None), StoreType::Network, DataSeed::Personal).await;
        assert!(matches!(result, Err(PointerError::UpdateError(UpdateError::InvalidData(_)))));
    }

    #[tokio::test]
    async fn test_get_pointer_success() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let pointer = create_test_pointer(PointerTargetKind::Chunk, 1);
        let address = pointer.address();
        let address_hex = hex::encode(address);

        mock_resolver_service.expect_is_immutable_address().returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .with(eq(address))
            .times(1)
            .returning(move |_| Ok(pointer.clone()));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let retrieved_pointer = service.get_pointer(address_hex.clone(), DataSeed::Personal).await.unwrap();

        assert_eq!(retrieved_pointer.content, TARGET_HEX);
        assert_eq!(retrieved_pointer.address, Some(address_hex));
        assert_eq!(retrieved_pointer.counter, Some(1));
        assert_eq!(retrieved_pointer.target_kind, Some("chunk".to_string()));
    }

    #[tokio::test]
    async fn test_get_pointer_pointer_target_kind() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let pointer = create_test_pointer(PointerTargetKind::Pointer, 0);
        let address_hex = hex::encode(pointer.address());

        mock_resolver_service.expect_is_immutable_address().returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .returning(move |_| Ok(pointer.clone()));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let retrieved_pointer = service.get_pointer(address_hex, DataSeed::Personal).await.unwrap();

        assert_eq!(retrieved_pointer.counter, Some(0));
        assert_eq!(retrieved_pointer.target_kind, Some("pointer".to_string()));
    }

    #[tokio::test]
    async fn test_get_pointer_by_name_derives_address() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "test-pointer");
        let address = pointer_address(&owner);
        let record = create_record(&owner, &pointer_sk, PointerTargetKind::Chunk, 0);

        mock_resolver_service.expect_is_immutable_address().returning(|_| false);
        mock_pointer_caching_client
            .expect_pointer_get()
            .with(eq(address))
            .times(1)
            .returning(move |_| Ok(record.clone()));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let retrieved_pointer = service.get_pointer("test-pointer".to_string(), data_seed).await.unwrap();

        assert_eq!(retrieved_pointer.address, Some(hex::encode(address)));
    }

    #[tokio::test]
    async fn test_get_pointer_name_without_key_error() {
        let mut mock_resolver_service = MockResolverService::default();

        mock_resolver_service.expect_is_immutable_address().returning(|_| false);

        let service = PointerService::new(MockPointerCachingClient::default(), test_config(), mock_resolver_service);
        let result = service.get_pointer("not-a-pointer".to_string(), DataSeed::Personal).await;

        assert!(matches!(result, Err(PointerError::GetError(GetError::DerivationKeyMissing(_)))));
    }

    #[tokio::test]
    async fn test_get_pointer_not_found_error() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();

        mock_resolver_service.expect_is_immutable_address().returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .returning(|_| Err(PointerError::GetError(GetError::RecordNotFound("Not found".to_string()))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let result = service.get_pointer(TARGET_HEX.to_string(), DataSeed::Personal).await;

        assert!(matches!(result, Err(PointerError::GetError(GetError::RecordNotFound(_)))));
    }

    #[tokio::test]
    async fn test_update_pointer_final_transfers() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "test-pointer");
        let target = PointerTarget::new(PointerTargetKind::Pointer, XorName::from_hex(TARGET_HEX).unwrap());
        let record = ant_core::data::Pointer::sign(&pointer_sk, &owner, ant_core::data::FINAL_COUNTER, target).unwrap();

        mock_resolver_service.expect_is_immutable_address().returning(|_| false);
        mock_pointer_caching_client.expect_pointer_update().never();
        mock_pointer_caching_client
            .expect_pointer_update_final()
            .withf(|_, _, t, _| t.kind() == Some(PointerTargetKind::Pointer))
            .times(1)
            .returning(move |_, _, _, _| Ok(Written::new(record.clone(), Some(3))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), mock_resolver_service);
        let request = pointer_request(Some("test-pointer"), Some("pointer")).with_final(true);
        let updated = service.update_pointer("test-pointer".to_string(), request, StoreType::Network, data_seed).await.unwrap();

        assert_eq!(updated.is_final, Some(true));
        assert_eq!(updated.counter, Some(ant_core::data::FINAL_COUNTER));
        assert_eq!(updated.target_kind, Some("pointer".to_string()));
    }

    #[tokio::test]
    async fn test_create_pointer_final_freezes() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let (data_seed, secret_key) = custom_data_seed();
        let (owner, pointer_sk) = pointer_key_from_name(&secret_key, "frozen");
        let target = PointerTarget::new(PointerTargetKind::Chunk, XorName::from_hex(TARGET_HEX).unwrap());
        let record = ant_core::data::Pointer::sign(&pointer_sk, &owner, ant_core::data::FINAL_COUNTER, target).unwrap();

        mock_pointer_caching_client.expect_pointer_create().never();
        mock_pointer_caching_client
            .expect_pointer_finalize()
            .times(1)
            .returning(move |_, _, _, _| Ok(Written::new(record.clone(), Some(3))));

        let service = PointerService::new(mock_pointer_caching_client, test_config(), MockResolverService::default());
        let request = pointer_request(Some("frozen"), None).with_final(true);
        let created = service.create_pointer(request, StoreType::Memory, data_seed).await.unwrap();

        assert_eq!(created.is_final, Some(true));
        assert_eq!(created.target_kind, Some("chunk".to_string()));
    }

    #[tokio::test]
    async fn test_get_named_address_matches_resolver_key_derivation() {
        let config = test_config();
        let resolver_key = config.get_resolver_private_key().unwrap();
        let (owner, _) = pointer_key_from_name(&resolver_key, "example");
        let service = PointerService::new(MockPointerCachingClient::default(), config, MockResolverService::default());

        assert_eq!(service.get_named_address("example", DataSeed::Resolver).unwrap(), hex::encode(pointer_address(&owner)));
        assert_ne!(service.get_named_address("example", DataSeed::Resolver).unwrap(), service.get_named_address("other", DataSeed::Resolver).unwrap());
    }

    #[tokio::test]
    async fn test_names_have_one_format() {
        let config = AntTpConfig::try_parse_from(&["anttp", "--app-private-seed", "the seed of the owner"]).unwrap();
        let mut mock_resolver_service = MockResolverService::default();
        mock_resolver_service.expect_is_immutable_address().returning(|_| false);
        // the pointer client panics on any lookup or write
        let service = PointerService::new(MockPointerCachingClient::default(), config, mock_resolver_service);
        let seed = DataSeed::Personal;
        assert_eq!(service.get_named_address("My-Cat", seed.clone()).unwrap(), service.get_named_address("my-cat", seed.clone()).unwrap());

        for name in ["", "my.cat", "my cat", "my_cat", "café", "123", "com", "personal", TARGET_HEX] {
            let created = service.create_pointer(pointer_request(Some(name), None), StoreType::Network, seed.clone()).await;
            assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))), "[{}]", name);
            let updated = service.update_pointer("my-cat".to_string(), pointer_request(Some(name), None), StoreType::Network, seed.clone()).await;
            assert!(matches!(updated, Err(PointerError::UpdateError(UpdateError::InvalidData(_)))), "[{}]", name);
            if name != TARGET_HEX {
                let fetched = service.get_pointer(name.to_string(), seed.clone()).await;
                assert!(matches!(fetched, Err(PointerError::GetError(GetError::BadAddress(_)))), "[{}]", name);
            }
        }
    }
}

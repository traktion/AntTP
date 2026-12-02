#[double]
use crate::client::PointerCachingClient;
use crate::error::pointer_error::PointerError;
use crate::error::GetError;
#[double]
use crate::service::resolver_service::ResolverService;
use ant_core::data::{PointerTargetKind, XorName};
use hex::FromHex;
use log::info;
use mockall_double::double;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

// todo: #232 step B - re-add create/update (ML-DSA-65 keys derived from name) against the ant-core pointer API

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Pointer {
    pub name: Option<String>,
    pub content: String,
    #[schema(read_only)]
    pub address: Option<String>,
    pub counter: Option<u64>,
    #[schema(read_only)]
    pub cost: Option<String>,
    /// Target type of the pointer content (chunk|pointer)
    #[schema(read_only)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
}

impl Pointer {
    pub fn new(name: Option<String>, content: String, address: Option<String>, counter: Option<u64>, cost: Option<String>, target_kind: Option<String>) -> Self {
        Pointer { name, content, address, counter, cost, target_kind }
    }
}

#[derive(Clone)]
pub struct PointerService {
    pointer_caching_client: PointerCachingClient,
    resolver_service: ResolverService,
}

impl PointerService {

    pub fn new(pointer_caching_client: PointerCachingClient, resolver_service: ResolverService) -> Self {
        PointerService { pointer_caching_client, resolver_service }
    }

    async fn resolve_address(&self, address: String) -> Result<XorName, PointerError> {
        let resolved_address = if self.resolver_service.is_immutable_address(&address) {
            address
        } else {
            match self.resolver_service.resolve_name(&address).await {
                Some(resolved_address) => resolved_address,
                None => return Err(PointerError::GetError(GetError::BadAddress(
                    format!("Address [{}] is not a valid pointer address or resolvable name", address))))
            }
        };
        Ok(XorName::from_hex(resolved_address.as_str())?)
    }

    pub async fn get_pointer(&self, address: String) -> Result<Pointer, PointerError> {
        let pointer_address = self.resolve_address(address).await?;
        let pointer_address_hex = hex::encode(pointer_address);

        info!("Get pointer with resolved_address [{}]", pointer_address_hex);
        let pointer = self.pointer_caching_client.pointer_get(&pointer_address).await?;
        let target = pointer.target();
        let target_hex = hex::encode(target.address);
        let target_kind = match target.kind() {
            Some(PointerTargetKind::Chunk) => "chunk".to_string(),
            Some(PointerTargetKind::Pointer) => "pointer".to_string(),
            None => format!("unknown({})", target.kind_tag()),
        };
        info!("Retrieved pointer at address [{}] value [{}] kind [{}]", pointer_address_hex, target_hex, target_kind);
        Ok(Pointer::new(None, target_hex, Some(pointer_address_hex), Some(pointer.counter()), None, Some(target_kind)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::pointer_caching_client::MockPointerCachingClient;
    use crate::service::resolver_service::MockResolverService;
    use ant_core::data::{ml_dsa_65, pointer_address, PointerTarget};
    use mockall::predicate::*;

    const TARGET_HEX: &str = "b40e045a6fbed33b27039aa8383c9dbf286e19a7265141c2da3085e0c8571527";

    fn create_test_pointer(kind: PointerTargetKind, counter_updates: u64) -> ant_core::data::Pointer {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[7u8; 32]);
        let target = PointerTarget::new(kind, XorName::from_hex(TARGET_HEX).unwrap());
        let mut pointer = ant_core::data::Pointer::create(&secret_key, &owner, target).unwrap();
        for _ in 0..counter_updates {
            pointer = pointer.update(&secret_key, target).unwrap();
        }
        assert_eq!(pointer.address(), pointer_address(&owner));
        pointer
    }

    #[tokio::test]
    async fn test_get_pointer_success() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let pointer = create_test_pointer(PointerTargetKind::Chunk, 1);
        let address = pointer.address();
        let address_hex = hex::encode(address);

        mock_resolver_service
            .expect_is_immutable_address()
            .returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .with(eq(address))
            .times(1)
            .returning(move |_| Ok(pointer.clone()));

        let service = PointerService::new(mock_pointer_caching_client, mock_resolver_service);
        let retrieved_pointer = service.get_pointer(address_hex.clone()).await.unwrap();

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

        mock_resolver_service
            .expect_is_immutable_address()
            .returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .returning(move |_| Ok(pointer.clone()));

        let service = PointerService::new(mock_pointer_caching_client, mock_resolver_service);
        let retrieved_pointer = service.get_pointer(address_hex).await.unwrap();

        assert_eq!(retrieved_pointer.counter, Some(0));
        assert_eq!(retrieved_pointer.target_kind, Some("pointer".to_string()));
    }

    #[tokio::test]
    async fn test_get_pointer_resolves_name() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();
        let pointer = create_test_pointer(PointerTargetKind::Chunk, 0);
        let address = pointer.address();
        let address_hex = hex::encode(address);

        mock_resolver_service
            .expect_is_immutable_address()
            .returning(|_| false);
        let resolved = address_hex.clone();
        mock_resolver_service
            .expect_resolve_name()
            .with(eq("my-bookmark".to_string()))
            .times(1)
            .returning(move |_| Some(resolved.clone()));
        mock_pointer_caching_client
            .expect_pointer_get()
            .with(eq(address))
            .times(1)
            .returning(move |_| Ok(pointer.clone()));

        let service = PointerService::new(mock_pointer_caching_client, mock_resolver_service);
        let retrieved_pointer = service.get_pointer("my-bookmark".to_string()).await.unwrap();

        assert_eq!(retrieved_pointer.address, Some(address_hex));
    }

    #[tokio::test]
    async fn test_get_pointer_unresolvable_address_error() {
        let mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();

        mock_resolver_service
            .expect_is_immutable_address()
            .returning(|_| false);
        mock_resolver_service
            .expect_resolve_name()
            .returning(|_| None);

        let service = PointerService::new(mock_pointer_caching_client, mock_resolver_service);
        let result = service.get_pointer("not-a-pointer".to_string()).await;

        assert!(matches!(result, Err(PointerError::GetError(GetError::BadAddress(_)))));
    }

    #[tokio::test]
    async fn test_get_pointer_not_found_error() {
        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        let mut mock_resolver_service = MockResolverService::default();

        mock_resolver_service
            .expect_is_immutable_address()
            .returning(|_| true);
        mock_pointer_caching_client
            .expect_pointer_get()
            .returning(|_| Err(PointerError::GetError(GetError::RecordNotFound("Not found".to_string()))));

        let service = PointerService::new(mock_pointer_caching_client, mock_resolver_service);
        let result = service.get_pointer(TARGET_HEX.to_string()).await;

        assert!(matches!(result, Err(PointerError::GetError(GetError::RecordNotFound(_)))));
    }
}
